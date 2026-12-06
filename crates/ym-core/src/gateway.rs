//! Local gateway: OpenAI-compatible (`/v1/chat/completions`, ...) and
//! Anthropic-compatible (`/v1/messages`) entry points on 127.0.0.1.
//!
//! * Clients authenticate with the local API key (`Authorization: Bearer` or `x-api-key`).
//! * `model: "auto"` lets the gateway pick: the best free model (by quality) that one of
//!   the user's accounts serves and that supports what the request needs (tools, images),
//!   then the next one. A model name from the model square (e.g. `DeepSeek V4.1 Flash`)
//!   goes to every account serving that model, whatever the provider calls it.
//! * Otherwise `model` is the provider's own model id. The gateway picks an enabled account
//!   that offers it, skipping accounts that hit their local cap or were rate limited.
//! * On 429 / 402 / auth errors / 5xx / timeouts it moves on to the next candidate before
//!   any byte reaches the client. `<account>/<model>` pins a specific account.
//! * When a provider reports in its response headers (the catalog's `quota_headers`) that nothing is
//!   left, the account is paused until the reset the provider gives, so the next request goes elsewhere
//!   without waiting for a 429. Local counting goes on as well; whichever runs out first stops the account.
//! * Requests are forwarded with the user's own key; usage is recorded locally.
//! * Pure forwarding: OpenAI-format requests go to the provider's OpenAI endpoint,
//!   Claude-format requests go to the provider's native Anthropic endpoint. No format
//!   conversion; a provider without a native Claude endpoint returns an error.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{json, Value};

use crate::accounts::{Account, SecretStore};
use crate::ledger::Ledger;
use crate::limits::{Limit, Unit, Window};
use crate::quota::{self, RemoteStatus};
use crate::routing::{Needs, Route, AUTO};

/// Upper bound on upstream attempts for one request, so a bad request does not walk every account.
const MAX_ATTEMPTS: usize = 8;
/// Longest pause taken from a provider's `Retry-After`: an absurd value must not park an account for hours;
/// if the provider still refuses after this, the next 429 pauses it again.
const MAX_RETRY_AFTER_SECS: i64 = 3600;
/// Longest pause taken from a provider-reported reset of an exhausted quota (daily quotas reset within a day).
const MAX_RESET_SECS: f64 = 86_400.0;
/// Start of the pause reason set by [`Gateway::check_remote`], so a later check can lift its own pause.
const REMOTE_REASON: &str = "平台额度接口显示";
/// After a request is served, the provider's quota endpoint is asked again when its last answer is older than this.
const REMOTE_REFRESH_SECS: i64 = 600;
/// A provider's answer is used for routing decisions only while it is at most this old.
const REMOTE_FRESH_SECS: i64 = 1800;

pub struct Gateway {
    accounts: RwLock<Vec<Account>>,
    routes: RwLock<Vec<Route>>,
    api_key: RwLock<String>,
    ledger: Arc<Ledger>,
    secrets: Arc<dyn SecretStore>,
    client: reqwest::Client,
    /// Serialises check-and-reserve so concurrent requests cannot overshoot a cap.
    reserve: tokio::sync::Mutex<()>,
    /// Last answer of each account's provider quota endpoint.
    remote: RwLock<HashMap<String, RemoteStatus>>,
    /// Accounts whose provider quota endpoint is being asked right now (one check at a time per account).
    checking: std::sync::Mutex<std::collections::HashSet<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LimitUsage {
    pub label: String,
    pub unit: Unit,
    pub used: u64,
    pub cap: f64,
    pub amount: f64,
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountUsage {
    pub account_id: String,
    pub label: String,
    pub enabled: bool,
    pub blocked_until: Option<DateTime<Utc>>,
    pub blocked_reason: Option<String>,
    pub limits: Vec<LimitUsage>,
    pub today_requests: u64,
    pub today_tokens: u64,
    /// What the provider itself last reported (accounts whose provider quota endpoint the app can read).
    pub remote: Option<RemoteStatus>,
    /// Whether the app can read this account's provider quota endpoint at all.
    pub remote_supported: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelEntry {
    pub id: String,
    pub accounts: Vec<String>,
}

/// Error raised before a response from the provider is available.
struct GwError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl GwError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }

    fn openai(self) -> Response {
        (self.status, Json(json!({"error": {"message": self.message, "type": "yangmao_switch", "code": self.code}}))).into_response()
    }

    fn anthropic(self) -> Response {
        let kind = match self.status {
            StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
            StatusCode::UNAUTHORIZED => "authentication_error",
            StatusCode::NOT_FOUND => "not_found_error",
            StatusCode::BAD_REQUEST => "invalid_request_error",
            _ => "api_error",
        };
        (self.status, Json(json!({"type": "error", "error": {"type": kind, "message": self.message}}))).into_response()
    }
}

/// A request that has been accepted by one account's upstream.
struct Accepted {
    resp: reqwest::Response,
    row: i64,
    /// Account that served the request.
    account: String,
    /// `account/model` that served the request.
    served: String,
    /// Rough prompt size (request bytes / 4), used only when the provider reports no usage.
    prompt_estimate: u64,
}

/// List the model ids an OpenAI-compatible provider offers.
pub async fn fetch_models(client: &reqwest::Client, base_url: &str, key: &str) -> anyhow::Result<Vec<String>> {
    let v: Value = client.get(format!("{base_url}/models")).bearer_auth(key).send().await?.error_for_status()?.json().await?;
    let mut ids: Vec<String> = v
        .get("data")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string)).collect())
        .unwrap_or_default();
    ids.sort();
    ids.dedup();
    Ok(ids)
}

impl Gateway {
    pub fn new(accounts: Vec<Account>, api_key: String, ledger: Arc<Ledger>, secrets: Arc<dyn SecretStore>) -> Arc<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("YangmaoSwitch/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("http client");
        Arc::new(Self {
            accounts: RwLock::new(accounts),
            routes: RwLock::new(Vec::new()),
            api_key: RwLock::new(api_key),
            ledger,
            secrets,
            client,
            reserve: tokio::sync::Mutex::new(()),
            remote: RwLock::new(HashMap::new()),
            checking: std::sync::Mutex::new(std::collections::HashSet::new()),
        })
    }

    pub fn set_accounts(&self, accounts: Vec<Account>) {
        self.remote.write().unwrap().retain(|id, _| accounts.iter().any(|a| &a.id == id));
        *self.accounts.write().unwrap() = accounts;
    }

    /// Ask the provider how much is left on one account (its catalog `quota_api`, when the app can read that
    /// provider's format) and keep the answer for the usage page. While an amount that gates the free usage is
    /// used up (to the account's margin), the account is paused until the provider's reset (an hour when it
    /// gives none, at most a day); a pause from an earlier check is lifted once the provider reports enough.
    /// Returns None when the account has no readable endpoint or no key; while a check of the account is already
    /// running, returns the last answer instead of asking twice.
    pub async fn check_remote(&self, account_id: &str) -> Option<RemoteStatus> {
        let acct = self.accounts.read().unwrap().iter().find(|a| a.id == account_id).cloned()?;
        let api = acct.quota_api.clone().filter(|_| quota::supported(&acct.provider_id))?;
        let key = self.secrets.get(&acct.id)?;
        if !self.checking.lock().unwrap().insert(acct.id.clone()) {
            return self.remote.read().unwrap().get(&acct.id).cloned();
        }
        let now = Utc::now();
        let status = match quota::fetch(&self.client, &acct.provider_id, &api, &acct.base_url, &key).await {
            Ok(items) => RemoteStatus { checked_at: now, items, error: None },
            Err(e) => RemoteStatus { checked_at: now, items: Vec::new(), error: Some(e.to_string()) },
        };
        self.checking.lock().unwrap().remove(&acct.id);
        if status.error.is_none() {
            let paused = self.ledger.blocked_until(&acct.id, now).ok().flatten();
            match quota::exhausted(&status.items, acct.margin) {
                Some(r) => {
                    let until = r.resets_at.filter(|t| *t > now).unwrap_or(now + Duration::hours(1)).min(now + Duration::hours(24));
                    // a longer pause for another reason (e.g. a 402) stays as it is
                    if paused.as_ref().map_or(true, |(u, _)| *u < until) {
                        let why = format!("{REMOTE_REASON}{}只剩 {}{}", r.label, amount_text(r.left), quota::unit_text(&r.unit));
                        let _ = self.ledger.block(&acct.id, until, &why);
                    }
                }
                None => {
                    if paused.is_some_and(|(_, why)| why.starts_with(REMOTE_REASON)) {
                        let _ = self.ledger.block(&acct.id, now, "");
                    }
                }
            }
        }
        self.remote.write().unwrap().insert(acct.id.clone(), status.clone());
        Some(status)
    }

    /// Model routes from the model square data, best first (see [`crate::routing::parse`]).
    pub fn set_routes(&self, routes: Vec<Route>) {
        *self.routes.write().unwrap() = routes;
    }

    pub fn set_api_key(&self, key: String) {
        *self.api_key.write().unwrap() = key;
    }

    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        let expected = self.api_key.read().unwrap().clone();
        if expected.is_empty() {
            return false; // never an open entry, even if the settings lost the key
        }
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")));
        let x_key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
        bearer.map(str::trim) == Some(expected.as_str()) || x_key.map(str::trim) == Some(expected.as_str())
    }

    /// Models available through the gateway (plain ids, with the accounts offering them).
    pub fn models(&self) -> Vec<ModelEntry> {
        let accounts = self.accounts.read().unwrap().clone();
        let mut out: Vec<ModelEntry> = Vec::new();
        for a in accounts.iter().filter(|a| a.enabled) {
            for m in a.models.iter().filter(|m| a.keep_model(m)) {
                match out.iter_mut().find(|e| &e.id == m) {
                    Some(e) => e.accounts.push(a.id.clone()),
                    None => out.push(ModelEntry { id: m.clone(), accounts: vec![a.id.clone()] }),
                }
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Free models from the model square that at least one enabled account serves, best first.
    pub fn routed_models(&self) -> Vec<ModelEntry> {
        let accounts = self.accounts.read().unwrap().clone();
        let routes = self.routes.read().unwrap().clone();
        routes
            .iter()
            .filter_map(|r| {
                let ids: Vec<String> = route_accounts(r, &accounts, false).into_iter().map(|(a, _)| a.id).collect();
                (!ids.is_empty()).then(|| ModelEntry { id: r.name.clone(), accounts: dedup(ids) })
            })
            .collect()
    }

    /// Accounts that can serve `model`, in priority order, with the upstream model id.
    fn candidates(&self, model: &str, claude: bool, needs: Needs) -> Result<Vec<(Account, String)>, GwError> {
        let accounts = self.accounts.read().unwrap().clone();
        if model.eq_ignore_ascii_case(AUTO) {
            let routes = self.routes.read().unwrap().clone();
            let mut found: Vec<(Account, String)> = Vec::new();
            for r in routes.iter().filter(|r| needs.met_by(r)) {
                push_new(&mut found, route_accounts(r, &accounts, claude));
            }
            if found.is_empty() {
                return Err(GwError::new(
                    StatusCode::NOT_FOUND,
                    "no_free_model",
                    if claude {
                        "已启用的账号里没有能走 Claude 接口的免费模型，请改用 OpenAI 接口，或先添加有原生 Claude 接口的供应商账号（见“接入工具”页）"
                    } else {
                        "已启用的账号里没有符合要求的免费模型，请先在“我的账号”添加 Key 并测试连接"
                    },
                ));
            }
            return Ok(found);
        }
        let no_native = |a: &Account| {
            GwError::new(
                StatusCode::BAD_REQUEST,
                "claude_api_unavailable",
                format!("{} 没有原生 Claude 接口，请改用 OpenAI 接口（Base URL 加 /v1）", a.label),
            )
        };
        if let Some((prefix, rest)) = model.split_once('/') {
            if let Some(a) = accounts.iter().find(|a| a.id == prefix) {
                if !a.enabled {
                    return Err(GwError::new(StatusCode::FORBIDDEN, "account_disabled", format!("账号 {prefix} 已停用")));
                }
                if claude && a.anthropic_base_url.is_none() {
                    return Err(no_native(a));
                }
                return Ok(vec![(a.clone(), rest.to_string())]);
            }
        }
        let serving: Vec<&Account> = accounts.iter().filter(|a| a.serves(model)).collect();
        let mut found: Vec<(Account, String)> = serving
            .iter()
            .filter(|a| !claude || a.anthropic_base_url.is_some())
            .map(|a| ((*a).clone(), model.to_string()))
            .collect();
        // The same model on other providers, under their own ids.
        let routes = self.routes.read().unwrap().clone();
        if let Some(r) = routes.iter().find(|r| r.matches(model)) {
            push_new(&mut found, route_accounts(r, &accounts, claude));
        }
        if found.is_empty() && !serving.is_empty() {
            return Err(no_native(serving[0]));
        }
        if found.is_empty() {
            return Err(GwError::new(
                StatusCode::NOT_FOUND,
                "model_not_found",
                format!("已启用的账号里没有提供模型 {model}。可以用 GET /v1/models 查看可用模型，或写成 <账号>/<模型> 指定账号"),
            ));
        }
        Ok(found)
    }

    /// Why one more request must not go to this account, if it must not.
    /// * Local limits: one more request, or for tokens the requests still in flight (e.g. long streams) at the
    ///   average size of the finished ones, would pass the cap.
    /// * A fresh provider report of requests / tokens left (minus what was sent since the report) is held to the
    ///   same margin. It replaces the local calendar and one-time limits of its unit, since the provider knows
    ///   better (e.g. OpenRouter reports whether its 50 or 1000 a day tier applies); per-minute and other rolling
    ///   limits always count.
    fn exceeded(&self, acct: &Account, now: DateTime<Utc>) -> anyhow::Result<Option<String>> {
        let live = self.live_remote(acct, now);
        let local = |t: chrono::DateTime<chrono::Local>| t.format("%m-%d %H:%M").to_string();
        for l in acct.limits.iter().filter(|l| !superseded(l, &live)) {
            let since = l.window.start(now, acct.added_at);
            let t = self.ledger.totals_since(&acct.id, since)?;
            let used = if l.unit == Unit::Requests { t.requests } else { t.tokens };
            if self.would_pass(acct, l.unit, used as f64, l.cap, since)? {
                let reset = l.window.next_reset(now, acct.added_at).map(|t| format!("，{} 重置", local(t.with_timezone(&chrono::Local)))).unwrap_or_default();
                return Ok(Some(format!("已用到本地上限 {used}/{}（{}）{reset}", l.cap, l.label)));
            }
        }
        for (r, unit, reported_at) in &live {
            let t = self.ledger.totals_since(&acct.id, *reported_at)?;
            let left = r.left - if *unit == Unit::Requests { t.requests } else { t.tokens } as f64;
            let (used, cap) = match r.limit {
                Some(l) if l > 0.0 => (l - left, (l * acct.margin.clamp(0.05, 1.0)).floor().max(1.0)),
                _ => (-left, 0.0),
            };
            if self.would_pass(acct, *unit, used, cap, *reported_at)? {
                let reset = r.resets_at.map(|t| format!("，{} 重置", local(t.with_timezone(&chrono::Local)))).unwrap_or_default();
                return Ok(Some(format!("供应商报告的{}只剩 {}{}{reset}", r.label, amount_text(left.max(0.0)), quota::unit_text(&r.unit))));
            }
        }
        Ok(None)
    }

    /// Whether one more request would pass `cap`, `used` being counted since `since`.
    fn would_pass(&self, acct: &Account, unit: Unit, used: f64, cap: f64, since: DateTime<Utc>) -> anyhow::Result<bool> {
        Ok(match unit {
            Unit::Requests => used + 1.0 > cap,
            Unit::Tokens => {
                let (pending, avg) = self.ledger.pending_since(&acct.id, since)?;
                used + pending as f64 * avg.unwrap_or(0.0) >= cap
            }
        })
    }

    /// Amounts of requests or tokens that gate the account's free use, from a provider answer at most
    /// [`REMOTE_FRESH_SECS`] old whose period has not reset since, with their unit and the time of the answer.
    fn live_remote(&self, acct: &Account, now: DateTime<Utc>) -> Vec<(quota::Remote, Unit, DateTime<Utc>)> {
        let map = self.remote.read().unwrap();
        let Some(s) = map.get(&acct.id).filter(|s| s.error.is_none() && now - s.checked_at <= Duration::seconds(REMOTE_FRESH_SECS)) else {
            return Vec::new();
        };
        s.items
            .iter()
            .filter(|r| r.gates_free && r.resets_at.map_or(true, |t| t > now))
            .filter_map(|r| {
                let unit = match r.unit.as_str() {
                    "requests" => Unit::Requests,
                    "tokens" => Unit::Tokens,
                    _ => return None,
                };
                Some((r.clone(), unit, s.checked_at))
            })
            .collect()
    }

    /// After a request was served by `account_id`: ask its provider again in the background when the last answer
    /// is older than [`REMOTE_REFRESH_SECS`]. Accounts that are not used are not asked this way.
    fn refresh_remote_soon(self: &Arc<Self>, account_id: &str) {
        let readable = self.accounts.read().unwrap().iter().any(|a| a.id == account_id && a.quota_api.is_some() && quota::supported(&a.provider_id));
        let stale = self.remote.read().unwrap().get(account_id).map_or(true, |s| Utc::now() - s.checked_at > Duration::seconds(REMOTE_REFRESH_SECS));
        if readable && stale {
            let (gw, id) = (self.clone(), account_id.to_string());
            tokio::spawn(async move {
                gw.check_remote(&id).await;
            });
        }
    }

    /// Try candidates in order until one upstream accepts the request.
    /// `build(account, upstream_model)` returns (url, body, native_anthropic).
    async fn dispatch(&self, cands: Vec<(Account, String)>, build: impl Fn(&Account, &str) -> (String, Value, bool)) -> Result<Accepted, GwError> {
        let mut reasons: Vec<String> = Vec::new();
        let mut attempts = 0usize;
        let total = cands.len();
        for (i, (acct, model)) in cands.into_iter().enumerate() {
            if attempts >= MAX_ATTEMPTS {
                reasons.push(format!("已尝试 {MAX_ATTEMPTS} 次，其余 {} 个未试", total - i));
                break;
            }
            let last = i + 1 == total;
            let row = {
                let _g = self.reserve.lock().await;
                let now = Utc::now();
                if let Ok(Some((until, why))) = self.ledger.blocked_until(&acct.id, now) {
                    reasons.push(format!("{} 暂停到 {}（{why}）", acct.id, until.with_timezone(&chrono::Local).format("%H:%M")));
                    continue;
                }
                match self.exceeded(&acct, now) {
                    Ok(Some(why)) => {
                        reasons.push(format!("{} {why}", acct.id));
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => return Err(GwError::new(StatusCode::INTERNAL_SERVER_ERROR, "ledger", e.to_string())),
                }
                match self.ledger.begin(&acct.id, &model, now) {
                    Ok(r) => r,
                    Err(e) => return Err(GwError::new(StatusCode::INTERNAL_SERVER_ERROR, "ledger", e.to_string())),
                }
            };
            let Some(key) = self.secrets.get(&acct.id) else {
                let _ = self.ledger.cancel(row);
                reasons.push(format!("{} 在钥匙串里没有 Key", acct.id));
                continue;
            };
            attempts += 1;
            let (url, body, native) = build(&acct, &model);
            let mut req = self.client.post(&url).bearer_auth(&key).json(&body);
            if native {
                req = req.header("x-api-key", &key).header("anthropic-version", "2023-06-01");
            }
            for (name, value) in provider_headers(&acct.provider_id) {
                req = req.header(*name, *value);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.ledger.cancel(row);
                    reasons.push(format!("{} 连接失败：{e}", acct.id));
                    continue;
                }
            };
            let status = resp.status().as_u16();
            let now = Utc::now();
            if status == 429 || status == 402 {
                let retry = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| retry_after_secs(v, now));
                let (dur, why) = if status == 402 {
                    (Duration::hours(1), "平台返回 402（额度或余额不足）")
                } else if let Some(secs) = retry {
                    (Duration::seconds(secs), "平台返回 429")
                } else if resp.text().await.unwrap_or_default().contains("insufficient_quota") {
                    // An OpenAI-style 429 `insufficient_quota` means the balance or quota is used up (e.g. Gonka
                    // Broker: "Balance exhausted"), not a short rate limit: wait as long as after a 402.
                    (Duration::hours(1), "平台返回 429（额度已用完）")
                } else {
                    (Duration::seconds(60), "平台返回 429")
                };
                let _ = self.ledger.block(&acct.id, now + dur, why);
                let _ = self.ledger.cancel(row);
                reasons.push(format!("{} {why}", acct.id));
                continue;
            }
            // Other failures that are about this account or model, not the request itself:
            // try the next candidate; the last one's error goes back to the client as is.
            if !last {
                let skip = match status {
                    401 | 403 => Some((Some(Duration::hours(1)), "Key 无效或没有权限")),
                    404 => Some((None, "平台上没有这个模型")),
                    408 | 500..=599 => Some((Some(Duration::seconds(30)), "平台暂时出错")),
                    _ => None,
                };
                if let Some((pause, why)) = skip {
                    if let Some(d) = pause {
                        let _ = self.ledger.block(&acct.id, now + d, &format!("{why}（{status}）"));
                    }
                    let _ = self.ledger.cancel(row);
                    reasons.push(format!("{}/{model} {why}（{status}）", acct.id));
                    continue;
                }
            }
            if !resp.status().is_success() {
                let _ = self.ledger.cancel(row);
            } else if let Some((until, header)) = exhausted_until(resp.headers(), &acct.quota_headers, now) {
                let _ = self.ledger.block(&acct.id, until, &format!("平台响应头 {header} 显示额度已用完"));
            }
            let prompt_estimate = serde_json::to_vec(&body).map(|b| b.len() as u64 / 4).unwrap_or(0);
            return Ok(Accepted { resp, row, account: acct.id.clone(), served: format!("{}/{model}", acct.id), prompt_estimate });
        }
        Err(GwError::new(StatusCode::TOO_MANY_REQUESTS, "local_quota_reached", format!("没有可用的账号：{}", reasons.join("；"))))
    }

    pub fn usage(&self) -> Vec<AccountUsage> {
        let now = Utc::now();
        let accounts = self.accounts.read().unwrap().clone();
        accounts
            .iter()
            .map(|a| {
                let live = self.live_remote(a, now);
                let limits = a
                    .limits
                    .iter()
                    .filter(|l| !superseded(l, &live))
                    .map(|l| {
                        let t = self.ledger.totals_since(&a.id, l.window.start(now, a.added_at)).unwrap_or_default();
                        LimitUsage {
                            label: l.label.clone(),
                            unit: l.unit,
                            used: if l.unit == Unit::Requests { t.requests } else { t.tokens },
                            cap: l.cap,
                            amount: l.amount,
                            resets_at: l.window.next_reset(now, a.added_at),
                        }
                    })
                    .collect();
                let today = self.ledger.totals_since(&a.id, now - Duration::hours(24)).unwrap_or_default();
                let blocked = self.ledger.blocked_until(&a.id, now).ok().flatten();
                AccountUsage {
                    account_id: a.id.clone(),
                    label: a.label.clone(),
                    enabled: a.enabled,
                    blocked_until: blocked.as_ref().map(|b| b.0),
                    blocked_reason: blocked.map(|b| b.1),
                    limits,
                    today_requests: today.requests,
                    today_tokens: today.tokens,
                    remote: self.remote.read().unwrap().get(&a.id).cloned(),
                    remote_supported: a.quota_api.is_some() && quota::supported(&a.provider_id),
                }
            })
            .collect()
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/v1/models", get(list_models))
            .route("/v1/messages", post(messages))
            .route("/v1/messages/count_tokens", post(count_tokens))
            .route("/v1/{*path}", post(openai))
            .with_state(self.clone())
    }

    /// Bind on 127.0.0.1 only and serve in the background.
    pub async fn serve(self: &Arc<Self>, port: u16) -> anyhow::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        let addr = listener.local_addr()?;
        let app = self.router();
        let handle = tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!("gateway stopped: {e}");
            }
        });
        Ok((addr, handle))
    }
}

/// Enabled accounts that serve one of the route's free offers, with the upstream id.
fn route_accounts(r: &Route, accounts: &[Account], claude: bool) -> Vec<(Account, String)> {
    let mut out = Vec::new();
    for o in &r.offers {
        for a in accounts.iter().filter(|a| a.enabled && a.provider_id == o.provider && a.keep_model(&o.model)) {
            // A fetched model list that lacks the id means this account cannot use it.
            if !a.models.is_empty() && !a.models.iter().any(|m| m == &o.model) {
                continue;
            }
            if claude && a.anthropic_base_url.is_none() {
                continue;
            }
            out.push((a.clone(), o.model.clone()));
        }
    }
    out
}

/// `Retry-After` as seconds (delta-seconds or an HTTP date), clamped to 1 s ..= [`MAX_RETRY_AFTER_SECS`].
fn retry_after_secs(v: &str, now: DateTime<Utc>) -> Option<i64> {
    let v = v.trim();
    let secs = match v.parse::<i64>() {
        Ok(s) => s,
        Err(_) => (DateTime::parse_from_rfc2822(v).ok()?.with_timezone(&Utc) - now).num_seconds(),
    };
    Some(secs.clamp(1, MAX_RETRY_AFTER_SECS))
}

/// `12`, `0.4`, `0.0035`: an amount without trailing zeros.
fn amount_text(x: f64) -> String {
    format!("{x:.4}").trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Whether a provider's fresh report (see [`Gateway::live_remote`]) replaces this local limit: same unit, and the
/// limit counts a calendar period or a one-time amount (rolling limits such as per-minute ones always count).
fn superseded(l: &Limit, live: &[(quota::Remote, Unit, DateTime<Utc>)]) -> bool {
    !matches!(l.window, Window::Rolling { .. }) && live.iter().any(|(_, unit, _)| *unit == l.unit)
}

/// Headers some providers need so that a request stays free.
fn provider_headers(provider_id: &str) -> &'static [(&'static str, &'static str)] {
    match provider_id {
        // "When you exceed the free quota and have credits, requests automatically continue on the paid tier at
        // the listed price. Send X-Free-Fallback: false to disable automatic fallback and receive 429 instead."
        // (https://bazaarlink.ai/docs)
        "bazaarlink" => &[("X-Free-Fallback", "false")],
        _ => &[],
    }
}

/// If one of `names` (the account's catalog-listed remaining-quota headers) reports nothing left, when the
/// account may be used again and which header said so; with several, the latest reset wins. The reset comes
/// from the matching `*-reset-*` header (or `x-ratelimit-reset`); without one, a minute, or an hour for
/// hourly / daily counters. Limit headers in the list are ignored.
fn exhausted_until(headers: &HeaderMap, names: &[String], now: DateTime<Utc>) -> Option<(DateTime<Utc>, String)> {
    let mut out: Option<(DateTime<Utc>, String)> = None;
    for name in names {
        let name = name.trim().to_ascii_lowercase();
        if !name.contains("remaining") {
            continue;
        }
        let left = headers.get(name.as_str()).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<f64>().ok());
        if !left.is_some_and(|n| n <= 0.0) {
            continue;
        }
        let secs = [name.replace("remaining", "reset"), "x-ratelimit-reset".to_string()]
            .iter()
            .find_map(|h| headers.get(h.as_str()).and_then(|v| v.to_str().ok()).and_then(|v| reset_secs(v, now)))
            .unwrap_or(if name.contains("day") || name.contains("hour") { 3600.0 } else { 60.0 });
        let until = now + Duration::milliseconds((secs.clamp(1.0, MAX_RESET_SECS) * 1000.0) as i64);
        if out.as_ref().map_or(true, |(u, _)| until > *u) {
            out = Some((until, name));
        }
    }
    out
}

/// Seconds until a provider-reported reset: a duration (`2m59.56s`, `7.66s`, `6ms`), a number (seconds to
/// wait, or a Unix time in seconds or milliseconds) or an HTTP / RFC 3339 date.
fn reset_secs(v: &str, now: DateTime<Utc>) -> Option<f64> {
    let v = v.trim();
    let now_s = now.timestamp_millis() as f64 / 1000.0;
    if let Ok(n) = v.parse::<f64>() {
        return Some(if n > 1e12 { n / 1000.0 - now_s } else if n > 1e9 { n - now_s } else { n });
    }
    if let Some(d) = duration_secs(v) {
        return Some(d);
    }
    let t = DateTime::parse_from_rfc2822(v).or_else(|_| DateTime::parse_from_rfc3339(v)).ok()?;
    Some(t.timestamp_millis() as f64 / 1000.0 - now_s)
}

/// `1h2m3.5s`, `2m59.56s`, `6ms` as seconds.
fn duration_secs(v: &str) -> Option<f64> {
    let (mut rest, mut total) = (v, 0.0);
    while !rest.is_empty() {
        let n = rest.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
        let num: f64 = rest[..n].parse().ok()?;
        rest = &rest[n..];
        let (unit, len) = if rest.starts_with("ms") {
            (0.001, 2)
        } else {
            match rest.as_bytes()[0] {
                b'h' => (3600.0, 1),
                b'm' => (60.0, 1),
                b's' => (1.0, 1),
                _ => return None,
            }
        };
        total += num * unit;
        rest = &rest[len..];
    }
    (!v.is_empty()).then_some(total)
}

/// Text a client actually received in one SSE `data:` event (OpenAI deltas or Anthropic text deltas).
fn delta_text_len(v: &Value) -> usize {
    let openai = v.pointer("/choices/0/delta/content").and_then(Value::as_str).map(str::len).unwrap_or(0)
        + v.pointer("/choices/0/delta/reasoning_content").and_then(Value::as_str).map(str::len).unwrap_or(0);
    let claude = v.pointer("/delta/text").and_then(Value::as_str).map(str::len).unwrap_or(0)
        + v.pointer("/delta/thinking").and_then(Value::as_str).map(str::len).unwrap_or(0)
        + v.pointer("/delta/partial_json").and_then(Value::as_str).map(str::len).unwrap_or(0);
    openai + claude
}

fn push_new(into: &mut Vec<(Account, String)>, more: Vec<(Account, String)>) {
    for c in more {
        if !into.iter().any(|(a, m)| a.id == c.0.id && m == &c.1) {
            into.push(c);
        }
    }
}

fn dedup(mut v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.retain(|x| seen.insert(x.clone()));
    v
}

fn usage_from(v: &Value) -> Option<(u64, u64)> {
    let u = v.get("usage").or_else(|| v.pointer("/message/usage"))?;
    if u.is_null() {
        return None;
    }
    let get = |k: &str| u.get(k).and_then(Value::as_u64);
    Some((get("prompt_tokens").or_else(|| get("input_tokens")).unwrap_or(0), get("completion_tokens").or_else(|| get("output_tokens")).unwrap_or(0)))
}

fn content_type(resp: &reqwest::Response) -> String {
    resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("application/json").to_string()
}

fn status_of(resp: &reqwest::Response) -> StatusCode {
    StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY)
}

/// Pass the upstream body through unchanged, recording usage found in it.
async fn passthrough(gw: Arc<Gateway>, a: Accepted, stream: bool) -> Response {
    let status = status_of(&a.resp);
    let ct = content_type(&a.resp);
    let ok = a.resp.status().is_success();
    let served = a.served.clone();
    if !ok || !stream {
        let bytes = a.resp.bytes().await.unwrap_or_default();
        if ok {
            let (p, c) = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| usage_from(&v)).unwrap_or((0, 0));
            let _ = gw.ledger.finish(a.row, status.as_u16(), p, c);
        }
        return Response::builder().status(status).header(header::CONTENT_TYPE, ct).header("x-yangmao-served-by", served).body(Body::from(bytes)).unwrap();
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    let row = a.row;
    let code = status.as_u16();
    let prompt_estimate = a.prompt_estimate;
    tokio::spawn(async move {
        let mut up = a.resp.bytes_stream();
        let mut buf = String::new();
        let mut usage = (0u64, 0u64);
        let mut seen_usage = false;
        let mut text_bytes = 0usize;
        while let Some(chunk) = up.next().await {
            match chunk {
                Ok(b) => {
                    buf.push_str(&String::from_utf8_lossy(&b));
                    while let Some(i) = buf.find('\n') {
                        let line: String = buf.drain(..=i).collect();
                        if let Some(data) = line.trim().strip_prefix("data:") {
                            let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { continue };
                            text_bytes += delta_text_len(&v);
                            if let Some(u) = usage_from(&v) {
                                seen_usage = true;
                                usage = (usage.0.max(u.0), usage.1.max(u.1));
                            }
                        }
                    }
                    if tx.send(Ok(b)).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e))).await;
                    break;
                }
            }
        }
        // A stream cut short (client closed it, provider dropped it) usually carries no usage: count an estimate
        // instead of zero, erring high (about 2 bytes per token) so the local cap is not undercounted.
        if !seen_usage {
            usage = (prompt_estimate, text_bytes.div_ceil(2) as u64);
        }
        let _ = gw.ledger.finish(row, code, usage.0, usage.1);
    });
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) }));
    Response::builder().status(status).header(header::CONTENT_TYPE, ct).header("x-yangmao-served-by", served).body(body).unwrap()
}

async fn list_models(State(gw): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if !gw.authorized(&headers) {
        return GwError::new(StatusCode::UNAUTHORIZED, "invalid_api_key", "本机入口的 API Key 不对，请在羊毛switch“接入工具”页复制").openai();
    }
    let mut data: Vec<Value> = vec![json!({"id": AUTO, "object": "model", "owned_by": "yangmao-switch", "type": "model", "display_name": "自动选择（最好的可用免费模型）"})];
    data.extend(
        gw.models()
            .into_iter()
            .map(|m| json!({"id": m.id, "object": "model", "owned_by": m.accounts.join(","), "type": "model", "display_name": m.id})),
    );
    Json(json!({"object": "list", "data": data, "has_more": false})).into_response()
}

async fn openai(State(gw): State<Arc<Gateway>>, Path(path): Path<String>, headers: HeaderMap, body: Bytes) -> Response {
    if !gw.authorized(&headers) {
        return GwError::new(StatusCode::UNAUTHORIZED, "invalid_api_key", "本机入口的 API Key 不对，请在羊毛switch“接入工具”页复制").openai();
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return GwError::new(StatusCode::BAD_REQUEST, "invalid_json", format!("请求体不是合法 JSON：{e}")).openai(),
    };
    let Some(model) = req.get("model").and_then(Value::as_str).map(str::to_string) else {
        return GwError::new(StatusCode::BAD_REQUEST, "missing_model", "缺少 model 字段").openai();
    };
    let cands = match gw.candidates(&model, false, Needs::of(&req)) {
        Ok(c) => c,
        Err(e) => return e.openai(),
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let is_chat = path.ends_with("chat/completions");
    let accepted = gw
        .dispatch(cands, |acct, m| {
            let mut b = req.clone();
            b["model"] = json!(m);
            if stream && is_chat && b.get("stream_options").is_none() {
                b["stream_options"] = json!({"include_usage": true});
            }
            (format!("{}/{}", acct.base_url, path), b, false)
        })
        .await;
    match accepted {
        Ok(a) => {
            gw.refresh_remote_soon(&a.account);
            passthrough(gw, a, stream).await
        }
        Err(e) => e.openai(),
    }
}

async fn messages(State(gw): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    if !gw.authorized(&headers) {
        return GwError::new(StatusCode::UNAUTHORIZED, "invalid_api_key", "本机入口的 API Key 不对，请在羊毛switch“接入工具”页复制").anthropic();
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return GwError::new(StatusCode::BAD_REQUEST, "invalid_json", format!("请求体不是合法 JSON：{e}")).anthropic(),
    };
    let Some(model) = req.get("model").and_then(Value::as_str).map(str::to_string) else {
        return GwError::new(StatusCode::BAD_REQUEST, "missing_model", "缺少 model 字段").anthropic();
    };
    let cands = match gw.candidates(&model, true, Needs::of(&req)) {
        Ok(c) => c,
        Err(e) => return e.anthropic(),
    };
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let accepted = gw
        .dispatch(cands, |acct, m| {
            let mut b = req.clone();
            b["model"] = json!(m);
            let base = acct.anthropic_base_url.as_deref().unwrap_or_default().trim_end_matches('/');
            (format!("{base}/v1/messages"), b, true)
        })
        .await;
    match accepted {
        Ok(a) => {
            gw.refresh_remote_soon(&a.account);
            passthrough(gw, a, stream).await
        }
        Err(e) => e.anthropic(),
    }
}

/// Forwarded to the provider's native endpoint; not counted against the request quota.
async fn count_tokens(State(gw): State<Arc<Gateway>>, headers: HeaderMap, body: Bytes) -> Response {
    if !gw.authorized(&headers) {
        return GwError::new(StatusCode::UNAUTHORIZED, "invalid_api_key", "本机入口的 API Key 不对").anthropic();
    }
    let mut req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = req.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
    let (acct, m) = match gw.candidates(&model, true, Needs::of(&req)) {
        Ok(mut c) => c.remove(0),
        Err(e) => return e.anthropic(),
    };
    let Some(key) = gw.secrets.get(&acct.id) else {
        return GwError::new(StatusCode::UNAUTHORIZED, "missing_key", format!("{} 在钥匙串里没有 Key", acct.id)).anthropic();
    };
    req["model"] = json!(m);
    let base = acct.anthropic_base_url.as_deref().unwrap_or_default().trim_end_matches('/').to_string();
    let resp = match gw
        .client
        .post(format!("{base}/v1/messages/count_tokens"))
        .bearer_auth(&key)
        .header("x-api-key", &key)
        .header("anthropic-version", "2023-06-01")
        .json(&req)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return GwError::new(StatusCode::BAD_GATEWAY, "upstream_unreachable", format!("连接 {} 失败：{e}", acct.label)).anthropic(),
    };
    let status = status_of(&resp);
    let ct = content_type(&resp);
    let bytes = resp.bytes().await.unwrap_or_default();
    Response::builder().status(status).header(header::CONTENT_TYPE, ct).body(Body::from(bytes)).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{Limit, Unit, Window};

    struct Keys;
    impl SecretStore for Keys {
        fn get(&self, _: &str) -> Option<String> {
            Some("test-key".into())
        }
    }

    async fn mock_upstream() -> String {
        let app = Router::new()
            .route(
                "/v1/chat/completions",
                post(|headers: HeaderMap, Json(v): Json<Value>| async move {
                    let auth = headers.get("authorization").and_then(|h| h.to_str().ok()).unwrap_or("").to_string();
                    if v["model"] == "boom" {
                        return (StatusCode::INTERNAL_SERVER_ERROR, "upstream down").into_response();
                    }
                    if v["model"] == "last" {
                        // served, but the provider says nothing is left until the reset
                        let body = Json(json!({"id": "x", "model": "last", "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "hi"}}],
                            "usage": {"prompt_tokens": 1, "completion_tokens": 1}}));
                        return ([("x-ratelimit-remaining-requests", "0"), ("x-ratelimit-reset-requests", "30s")], body).into_response();
                    }
                    if v["model"] == "broke" {
                        let err = json!({"error": {"message": "Balance exhausted. Top up to continue", "type": "insufficient_quota", "code": "insufficient_quota"}});
                        return (StatusCode::TOO_MANY_REQUESTS, Json(err)).into_response();
                    }
                    if v["stream"] == true {
                        let sse = "data: {\"id\":\"1\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
                        return ([(header::CONTENT_TYPE, "text/event-stream")], sse.to_string()).into_response();
                    }
                    Json(json!({"id": "x", "model": v["model"], "auth": auth,
                        "free_fallback": headers.get("x-free-fallback").and_then(|h| h.to_str().ok()),
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "hello"}}],
                        "usage": {"prompt_tokens": 7, "completion_tokens": 3}}))
                    .into_response()
                }),
            )
            .route("/v1/models", get(|| async { Json(json!({"data": [{"id": "a:free"}, {"id": "b"}]})) }))
            .route(
                "/v1/messages",
                post(|Json(v): Json<Value>| async move {
                    Json(json!({"id": "msg_1", "type": "message", "role": "assistant", "model": v["model"],
                        "content": [{"type": "text", "text": "hi"}], "stop_reason": "end_turn", "usage": {"input_tokens": 9, "output_tokens": 2}}))
                }),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}/v1")
    }

    fn acct(id: &str, base: &str, cap: f64) -> Account {
        Account {
            id: id.into(),
            provider_id: id.into(),
            label: id.into(),
            base_url: base.into(),
            enabled: true,
            margin: 1.0,
            limits: vec![Limit { unit: Unit::Requests, cap, amount: cap, window: Window::Rolling { seconds: 60 }, label: format!("{cap} requests / minute") }],
            added_at: Utc::now(),
            anthropic_base_url: None,
            model_suffix: None,
            models: vec!["m1".into()],
            quota_headers: Vec::new(),
            quota_api: None,
        }
    }

    async fn start(accounts: Vec<Account>) -> (Arc<Gateway>, String) {
        let gw = Gateway::new(accounts, "local-key".into(), Arc::new(Ledger::in_memory().unwrap()), Arc::new(Keys));
        let (addr, _h) = gw.serve(0).await.unwrap();
        (gw, format!("http://{addr}"))
    }

    #[tokio::test]
    async fn requires_local_key() {
        let base = mock_upstream().await;
        let (_gw, url) = start(vec![acct("a", &base, 5.0)]).await;
        let c = reqwest::Client::new();
        let r = c.post(format!("{url}/v1/chat/completions")).json(&json!({"model": "m1"})).send().await.unwrap();
        assert_eq!(r.status(), 401);
        let r = c.post(format!("{url}/v1/chat/completions")).header("x-api-key", "local-key").json(&json!({"model": "m1"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
    }

    #[tokio::test]
    async fn falls_through_to_next_account_and_caps() {
        let base = mock_upstream().await;
        let (gw, url) = start(vec![acct("a", &base, 1.0), acct("b", &base, 1.0)]).await;
        let c = reqwest::Client::new();
        let call = || c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "m1", "messages": []})).send();
        assert_eq!(call().await.unwrap().status(), 200); // a
        let v: Value = call().await.unwrap().json().await.unwrap(); // b
        assert_eq!(v["model"], "m1");
        assert_eq!(v["auth"], "Bearer test-key");
        let r = call().await.unwrap();
        assert_eq!(r.status(), 429);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["code"], "local_quota_reached");
        let u = gw.usage();
        assert_eq!(u.iter().map(|x| x.today_requests).sum::<u64>(), 2);
        assert_eq!(u.iter().map(|x| x.today_tokens).sum::<u64>(), 20);
    }

    #[tokio::test]
    async fn explicit_account_prefix_and_unknown_model() {
        let base = mock_upstream().await;
        let (_gw, url) = start(vec![acct("a", &base, 5.0)]).await;
        let c = reqwest::Client::new();
        let r = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "a/anything"})).send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["model"], "anything");
        let r = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "nope"})).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }

    #[tokio::test]
    async fn claude_needs_native_endpoint() {
        let base = mock_upstream().await;
        let root = base.trim_end_matches("/v1").to_string();
        let mut native = acct("n", &base, 5.0);
        native.anthropic_base_url = Some(root);
        let (gw, url) = start(vec![acct("a", &base, 5.0), native]).await;
        let c = reqwest::Client::new();
        let body = json!({"model": "m1", "max_tokens": 10, "messages": [{"role": "user", "content": "hi"}]});
        // Skips account "a" (no native endpoint) and forwards to "n" unchanged.
        let r = c.post(format!("{url}/v1/messages")).header("x-api-key", "local-key").json(&body).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["type"], "message");
        assert_eq!(v["usage"]["input_tokens"], 9);
        assert_eq!(gw.usage()[1].today_tokens, 9 + 2);
        // Pinning an account without a native endpoint is an error, not a conversion.
        let r = c.post(format!("{url}/v1/messages")).header("x-api-key", "local-key").json(&json!({"model": "a/m1", "max_tokens": 5, "messages": []})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["type"], "invalid_request_error");
    }

    fn routes() -> Vec<Route> {
        crate::routing::parse(&json!({"models": [
            {"id": "v/best", "name": "Best", "quality": 90, "tools": false,
             "offers": [{"provider": "a", "model": "boom", "access": "free"}]},
            {"id": "v/good", "name": "Good Model", "quality": 50, "tools": true,
             "offers": [{"provider": "a", "model": "good-a", "access": "quota"}, {"provider": "b", "model": "m1", "access": "free"}]}
        ]}))
    }

    #[tokio::test]
    async fn auto_picks_best_and_moves_on_after_errors() {
        let base = mock_upstream().await;
        let mut a = acct("a", &base, 5.0);
        a.models = vec!["boom".into(), "good-a".into()];
        let (gw, url) = start(vec![a, acct("b", &base, 5.0)]).await;
        gw.set_routes(routes());
        let c = reqwest::Client::new();
        // Best model's provider fails with 500, so the gateway goes on; "Good Model" serves free offers first (b) then quota (a).
        let r = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "auto", "messages": []})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()["x-yangmao-served-by"], "b/m1");
        // Tools needed: "Best" lacks tools and is skipped; a is paused for 30s after the 500.
        let r = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "auto", "tools": [{}], "messages": []})).send().await.unwrap();
        assert_eq!(r.headers()["x-yangmao-served-by"], "b/m1");
        // A model-square name reaches every provider serving it, under their own ids.
        let r = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "Good Model", "messages": []})).send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["model"], "m1");
        // /v1/models lists auto first.
        let v: Value = c.get(format!("{url}/v1/models")).bearer_auth("local-key").send().await.unwrap().json().await.unwrap();
        assert_eq!(v["data"][0]["id"], "auto");
        assert_eq!(gw.routed_models().iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["Best", "Good Model"]);
    }

    #[tokio::test]
    async fn single_candidate_returns_upstream_error() {
        let base = mock_upstream().await;
        let mut a = acct("a", &base, 5.0);
        a.models = vec!["boom".into()];
        let (_gw, url) = start(vec![a]).await;
        let r = reqwest::Client::new().post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "boom"})).send().await.unwrap();
        assert_eq!(r.status(), 500);
    }

    #[tokio::test]
    async fn provider_quota_report_replaces_daily_cap_and_pauses() {
        // an OpenRouter-style /key whose free daily counter the test sets
        let left = Arc::new(std::sync::atomic::AtomicI64::new(30));
        let shared = left.clone();
        let app = Router::new().route(
            "/v1/key",
            get(move || {
                let n = shared.load(std::sync::atomic::Ordering::SeqCst);
                async move { Json(json!({"data": {"free_model_daily_requests": {"limit": 50, "remaining": n, "used": 50 - n}, "limit": null, "limit_remaining": null}})) }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let mut a = acct("or", &base, 1.0);
        a.provider_id = "openrouter".into();
        a.quota_api = Some(format!("GET {base}/key"));
        // local cap of 1 a day (as if the catalog's smallest tier), already used
        a.limits = vec![Limit { unit: Unit::Requests, cap: 1.0, amount: 1.0, window: Window::Calendar { period: crate::limits::CalendarPeriod::Day, hour: 0, minute: 0, tz: "UTC".into() }, label: "1 / day".into() }];
        let gw = Gateway::new(vec![a.clone()], "k".into(), Arc::new(Ledger::in_memory().unwrap()), Arc::new(Keys));
        let r = gw.ledger.begin("or", "m1", Utc::now()).unwrap();
        gw.ledger.finish(r, 200, 1, 1).unwrap();
        assert!(gw.exceeded(&a, Utc::now()).unwrap().is_some());

        // the provider reports 30 of 50 left: that replaces the local daily cap
        let s = gw.check_remote("or").await.unwrap();
        assert_eq!((s.error, s.items[0].left), (None, 30.0));
        assert!(gw.exceeded(&a, Utc::now()).unwrap().is_none());
        let u = gw.usage();
        assert!(u[0].remote_supported && u[0].remote.is_some() && u[0].limits.is_empty());

        // used up: paused until the next UTC midnight
        left.store(0, std::sync::atomic::Ordering::SeqCst);
        gw.check_remote("or").await.unwrap();
        let (until, why) = gw.ledger.blocked_until("or", Utc::now()).unwrap().unwrap();
        let midnight = (Utc::now().date_naive() + chrono::Duration::days(1)).and_hms_opt(0, 0, 0).unwrap().and_utc();
        assert_eq!((until, why.starts_with(REMOTE_REASON)), (midnight, true));
        assert!(gw.exceeded(&a, Utc::now()).unwrap().is_some());

        // the provider has some again: the pause from the earlier check is lifted
        left.store(40, std::sync::atomic::Ordering::SeqCst);
        gw.check_remote("or").await.unwrap();
        assert!(gw.ledger.blocked_until("or", Utc::now()).unwrap().is_none());
    }

    #[tokio::test]
    async fn bazaarlink_requests_refuse_the_paid_fallback() {
        let base = mock_upstream().await;
        let mut bl = acct("bl", &base, 5.0);
        bl.provider_id = "bazaarlink".into();
        let (_gw, url) = start(vec![bl, acct("other", &base, 5.0)]).await;
        let c = reqwest::Client::new();
        for (model, want) in [("bl/m1", json!("false")), ("other/m1", Value::Null)] {
            let v: Value = c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": model})).send().await.unwrap().json().await.unwrap();
            assert_eq!(v["free_fallback"], want, "{model}");
        }
    }

    #[tokio::test]
    async fn insufficient_quota_429_pauses_an_hour() {
        let base = mock_upstream().await;
        let mut a = acct("a", &base, 5.0);
        a.models = vec!["broke".into()];
        let (gw, url) = start(vec![a]).await;
        let r = reqwest::Client::new().post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "broke"})).send().await.unwrap();
        assert_eq!(r.status(), 429);
        let u = gw.usage();
        let left = (u[0].blocked_until.unwrap() - Utc::now()).num_minutes();
        assert!((58..=60).contains(&left), "{left}");
        assert!(u[0].blocked_reason.as_deref().unwrap().contains("额度已用完"));
    }

    #[tokio::test]
    async fn provider_reported_exhaustion_pauses_account() {
        let base = mock_upstream().await;
        let mut a = acct("a", &base, 5.0);
        a.models = vec!["last".into()];
        a.quota_headers = vec!["x-ratelimit-remaining-requests".into()];
        let mut b = acct("b", &base, 5.0);
        b.models = vec!["last".into()]; // lists no quota headers, so they never pause it
        let (gw, url) = start(vec![a, b]).await;
        let c = reqwest::Client::new();
        let call = || c.post(format!("{url}/v1/chat/completions")).bearer_auth("local-key").json(&json!({"model": "last", "messages": []})).send();
        for want in ["a/last", "b/last", "b/last"] {
            let r = call().await.unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers()["x-yangmao-served-by"], want);
        }
        let u = gw.usage();
        let a = u.iter().find(|x| x.account_id == "a").unwrap();
        let left = (a.blocked_until.unwrap() - Utc::now()).num_seconds();
        assert!((20..=30).contains(&left), "{left}");
        assert!(a.blocked_reason.as_deref().unwrap().contains("x-ratelimit-remaining-requests"));
        assert!(u.iter().find(|x| x.account_id == "b").unwrap().blocked_until.is_none());
    }

    #[test]
    fn exhausted_quota_headers() {
        let now = Utc::now();
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut h = HeaderMap::new();
        h.insert("x-ratelimit-remaining-requests", "0".parse().unwrap());
        h.insert("x-ratelimit-reset-requests", "2m30s".parse().unwrap());
        h.insert("x-ratelimit-remaining-tokens", "5000".parse().unwrap());
        h.insert("x-ratelimit-limit-requests", "0".parse().unwrap());
        // only headers the catalog lists count, and a limit header is not what is left
        assert!(exhausted_until(&h, &[], now).is_none());
        assert!(exhausted_until(&h, &names(&["x-ratelimit-remaining-tokens", "x-ratelimit-limit-requests"]), now).is_none());
        let (until, which) = exhausted_until(&h, &names(&["X-RateLimit-Remaining-Requests", "x-ratelimit-remaining-tokens"]), now).unwrap();
        assert_eq!(((until - now).num_seconds(), which.as_str()), (150, "x-ratelimit-remaining-requests"));
        // without a reset header: a minute, or an hour for a daily counter; the later one wins
        let mut d = HeaderMap::new();
        d.insert("x-ratelimit-remaining-day", "0".parse().unwrap());
        d.insert("x-ratelimit-remaining-minute", "0".parse().unwrap());
        let (until, which) = exhausted_until(&d, &names(&["X-RateLimit-Remaining-Minute", "X-RateLimit-Remaining-Day"]), now).unwrap();
        assert_eq!(((until - now).num_seconds(), which.as_str()), (3600, "x-ratelimit-remaining-day"));
    }

    #[test]
    fn provider_reset_values() {
        let now = Utc::now();
        let near = |v: &str, want: f64, tol: f64| reset_secs(v, now).is_some_and(|s| (s - want).abs() <= tol);
        assert!(near("2m59.56s", 179.56, 0.001));
        assert!(near("7.66s", 7.66, 0.001));
        assert!(near("6ms", 0.006, 0.0001));
        assert!(near("1h0m0s", 3600.0, 0.001));
        assert!(near("30", 30.0, 0.001));
        assert!(near(&(now.timestamp() + 90).to_string(), 90.0, 1.0)); // Unix seconds
        assert!(near(&(now.timestamp_millis() + 90_000).to_string(), 90.0, 0.01)); // Unix milliseconds
        assert!(near(&(now + Duration::seconds(120)).to_rfc2822(), 120.0, 1.0));
        assert!(near(&(now + Duration::seconds(120)).to_rfc3339(), 120.0, 0.01));
        for bad in ["", "soon", "5x", "m5", "1.5.2s"] {
            assert_eq!(reset_secs(bad, now), None, "{bad}");
        }
    }

    #[test]
    fn retry_after_is_clamped() {
        let now = Utc::now();
        assert_eq!(retry_after_secs("30", now), Some(30));
        assert_eq!(retry_after_secs("999999", now), Some(MAX_RETRY_AFTER_SECS));
        assert_eq!(retry_after_secs("0", now), Some(1));
        let date = (now + Duration::seconds(120)).to_rfc2822();
        let s = retry_after_secs(&date, now).unwrap();
        assert!((118..=120).contains(&s), "{s}");
        assert_eq!(retry_after_secs("soon", now), None);
    }

    #[test]
    fn token_cap_counts_requests_in_flight() {
        let mut a = acct("a", "http://x", 0.0);
        a.limits = vec![Limit { unit: Unit::Tokens, cap: 1000.0, amount: 1000.0, window: Window::Rolling { seconds: 3600 }, label: "t".into() }];
        let gw = Gateway::new(vec![a.clone()], "k".into(), Arc::new(Ledger::in_memory().unwrap()), Arc::new(Keys));
        let now = Utc::now();
        let r = gw.ledger.begin("a", "m", now).unwrap();
        gw.ledger.finish(r, 200, 200, 200).unwrap(); // 400 used, average 400 per request
        assert!(gw.exceeded(&a, now).unwrap().is_none());
        gw.ledger.begin("a", "m", now).unwrap(); // a long stream still running: 400 + 400 estimated
        assert!(gw.exceeded(&a, now).unwrap().is_none());
        gw.ledger.begin("a", "m", now).unwrap(); // a second one: 400 + 800 >= 1000
        assert!(gw.exceeded(&a, now).unwrap().is_some());
    }

    #[test]
    fn empty_local_key_is_refused() {
        let gw = Gateway::new(vec![], String::new(), Arc::new(Ledger::in_memory().unwrap()), Arc::new(Keys));
        assert!(!gw.authorized(&HeaderMap::new()));
    }

    #[test]
    fn delta_text_counts_both_formats() {
        assert_eq!(delta_text_len(&json!({"choices": [{"delta": {"content": "hello"}}]})), 5);
        assert_eq!(delta_text_len(&json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}})), 2);
    }

    #[tokio::test]
    async fn fetches_models() {
        let base = mock_upstream().await;
        let ids = fetch_models(&reqwest::Client::new(), &base, "k").await.unwrap();
        assert_eq!(ids, vec!["a:free".to_string(), "b".to_string()]);
    }
}

//! Provider "how much is left" endpoints (the catalog's `onboarding.quota_api`).
//!
//! Every provider answers in its own format, so each supported provider has its own parser, written from the
//! provider's documentation; endpoints of other providers are not called. The user's own key is sent, so the
//! endpoint must stay on the provider's API domain.
//!
//! Not read, on purpose: Gonka Broker (`/test-auth` reports the key's rate cap, not a balance; running out shows
//! as a 429 `insufficient_quota`, see the gateway) and SimpleLLM (its free models ended on 2026-12-01).

use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use serde_json::Value;

/// One amount a provider reports for the account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Remote {
    /// What it is, shown in the app (e.g. "免费模型今日请求").
    pub label: String,
    /// `requests`, `tokens`, `usd` or `percent`.
    pub unit: String,
    pub left: f64,
    /// Total for the period, when the provider says.
    pub limit: Option<f64>,
    pub resets_at: Option<DateTime<Utc>>,
    /// Whether running out stops the free usage this app sends to the account (then the account is paused);
    /// e.g. a paid balance does not, free models keep working without it.
    pub gates_free: bool,
}

/// Result of the last check of one account.
#[derive(Debug, Clone, Serialize)]
pub struct RemoteStatus {
    pub checked_at: DateTime<Utc>,
    pub items: Vec<Remote>,
    pub error: Option<String>,
}

/// Reads the provider's answer; `now` is the time of the request.
type Parser = fn(&Value, DateTime<Utc>) -> anyhow::Result<Vec<Remote>>;

fn parser(provider_id: &str) -> Option<Parser> {
    let p: Parser = match provider_id {
        "openrouter" => openrouter,
        "vercel-ai-gateway" => vercel_ai_gateway,
        "bazaarlink" => bazaarlink,
        "zerolimitai" => zerolimitai,
        "pollinations" => pollinations,
        "dahl" => dahl,
        "synap" => synap,
        _ => return None,
    };
    Some(p)
}

/// Whether the app knows how to read this provider's quota endpoint.
pub fn supported(provider_id: &str) -> bool {
    parser(provider_id).is_some()
}

/// The unit as it reads after a number in Chinese text (with its leading space).
pub fn unit_text(unit: &str) -> String {
    match unit {
        "requests" => " 次".into(),
        "usd" => " 美元".into(),
        "percent" => "%".into(),
        other => format!(" {other}"),
    }
}

/// Absolute URL of a catalog `quota_api` (`GET https://…`, `https://…`, or a path on the API host). It must
/// stay on the API's own domain, over https: the user's key is sent there.
pub fn endpoint(quota_api: &str, base_url: &str) -> anyhow::Result<String> {
    let s = quota_api.trim();
    let s = s.strip_prefix("GET").map(str::trim_start).unwrap_or(s);
    let url = if s.starts_with('/') { url::Url::parse(base_url)?.join(s)? } else { url::Url::parse(s)? };
    crate::accounts::check_base_url(base_url, url.as_str())?;
    Ok(url.into())
}

/// Ask the provider, with the user's key, how much is left.
pub async fn fetch(client: &reqwest::Client, provider_id: &str, quota_api: &str, base_url: &str, key: &str) -> anyhow::Result<Vec<Remote>> {
    let parse = parser(provider_id).ok_or_else(|| anyhow::anyhow!("这个供应商的额度接口还没适配"))?;
    let url = endpoint(quota_api, base_url)?;
    let resp = client.get(url).bearer_auth(key).timeout(std::time::Duration::from_secs(20)).send().await?;
    let status = resp.status();
    if !status.is_success() {
        // the provider's own message often says what to do (e.g. Pollinations: give the key the usage permission)
        let body = resp.text().await.unwrap_or_default();
        let msg = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.pointer("/error/message").or_else(|| v.get("message")).and_then(Value::as_str).map(str::to_string))
            .map(|m| format!("：{}", m.chars().take(200).collect::<String>()))
            .unwrap_or_default();
        anyhow::bail!("额度接口返回 {status}{msg}");
    }
    parse(&resp.json::<Value>().await?, Utc::now())
}

/// The first amount that should stop the account: a gating amount used up to `margin` of its total (the same
/// safety margin as the local caps), or down to 0 when the provider gives no total.
pub fn exhausted(items: &[Remote], margin: f64) -> Option<&Remote> {
    let margin = margin.clamp(0.05, 1.0);
    items.iter().find(|r| {
        r.gates_free
            && match r.limit {
                // used >= margin of the total (with room for float error, e.g. 5 * 0.9)
                Some(l) if l > 0.0 => l - r.left >= l * margin * (1.0 - 1e-9),
                _ => r.left <= 0.0,
            }
    })
}

/* ---------- one parser per provider ---------- */

/// A number sent as a JSON number or as a decimal string (`"95.50"`).
fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn field(v: &Value, path: &str) -> anyhow::Result<f64> {
    v.pointer(path).and_then(number).ok_or_else(|| anyhow::anyhow!("返回里没有 {path}"))
}

fn time(v: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v?.as_str()?).ok().map(|t| t.with_timezone(&Utc))
}

fn next_utc_midnight(now: DateTime<Utc>) -> DateTime<Utc> {
    let day = now.date_naive().succ_opt().unwrap_or_else(|| now.date_naive());
    Utc.from_utc_datetime(&day.and_hms_opt(0, 0, 0).expect("midnight"))
}

fn item(label: &str, unit: &str, left: f64, limit: Option<f64>, resets_at: Option<DateTime<Utc>>, gates_free: bool) -> Remote {
    Remote { label: label.into(), unit: unit.into(), left, limit, resets_at, gates_free }
}

/// OpenRouter `GET /api/v1/key` (https://openrouter.ai/docs/api_reference/limits): `data.free_model_daily_requests`
/// `{used, limit, remaining}` is the daily counter "that gate[s] your free-model requests", per UTC day (`limit` is
/// 50 or 1000 depending on credits bought). `data.limit` / `limit_remaining` are the key's own USD cap (null when
/// unlimited), which only paid requests use. `remaining` can lag behind `used` (the docs show used 1004 of 1000).
fn openrouter(v: &Value, now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    let d = v.get("data").ok_or_else(|| anyhow::anyhow!("返回里没有 data"))?;
    let f = d.get("free_model_daily_requests").ok_or_else(|| anyhow::anyhow!("返回里没有 free_model_daily_requests"))?;
    let limit = field(f, "/limit")?;
    let left = match (f.get("remaining").and_then(number), f.get("used").and_then(number)) {
        (Some(r), Some(u)) => r.min(limit - u),
        (Some(r), None) => r,
        (None, Some(u)) => limit - u,
        (None, None) => anyhow::bail!("返回里没有 free_model_daily_requests.remaining"),
    };
    let mut out = vec![item("免费模型今日请求", "requests", left.max(0.0), Some(limit), Some(next_utc_midnight(now)), true)];
    if let (Some(cap), Some(rest)) = (d.get("limit").and_then(number), d.get("limit_remaining").and_then(number)) {
        out.push(item("Key 付费额度", "usd", rest.max(0.0), Some(cap), None, false));
    }
    Ok(out)
}

/// Vercel AI Gateway `GET /v1/credits` (https://vercel.com/docs/ai-gateway/sdks-and-apis/rest-api):
/// `{"balance": "95.50", "token_pass": {"remaining": "12.34", "resets_at": "…"} | null, "total_used": "4.50"}`,
/// USD as decimal strings; `balance` leaves out Token Pass credit. Every request needs a positive balance, 402
/// otherwise (https://vercel.com/docs/ai-gateway/faq), so the balance gates use unless a Token Pass has credit left.
fn vercel_ai_gateway(v: &Value, _now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    let balance = field(v, "/balance")?;
    let pass = v.get("token_pass").filter(|p| p.is_object());
    let pass_left = pass.and_then(|p| p.get("remaining")).and_then(number);
    let mut out = vec![item("AI Gateway 余额", "usd", balance, None, None, !pass_left.is_some_and(|p| p > 0.0))];
    if let (Some(p), Some(left)) = (pass, pass_left) {
        out.push(item("Token Pass", "usd", left, None, time(p.get("resets_at")), false));
    }
    Ok(out)
}

/// BazaarLink `GET /v1/key` (https://bazaarlink.ai/docs/api-reference): OpenRouter-style `data`; `limit_remaining`
/// is the key's USD limit left, or the account balance when the key has no limit. It does not report the free
/// models' daily units, so it never pauses the account (the gateway sends `X-Free-Fallback: false`, so free
/// requests are refused instead of charged once those units are used).
fn bazaarlink(v: &Value, _now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    let d = v.get("data").ok_or_else(|| anyhow::anyhow!("返回里没有 data"))?;
    Ok(vec![item("可用余额", "usd", field(d, "/limit_remaining")?, d.get("limit").and_then(number), None, false)])
}

/// ZeroLimitAI `GET /api/v1/usage` (https://www.zerolimitai.com/docs/api): `today {used, limit, remaining, resets_at}`
/// is the account's daily call quota (all keys share it, UTC day); over it requests get 429.
fn zerolimitai(v: &Value, now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    let t = v.get("today").ok_or_else(|| anyhow::anyhow!("返回里没有 today"))?;
    let resets = time(t.get("resets_at")).or_else(|| Some(next_utc_midnight(now)));
    Ok(vec![item("今日调用", "requests", field(t, "/remaining")?.max(0.0), t.get("limit").and_then(number), resets, true)])
}

/// Pollinations `GET /account/balance` (https://gen.pollinations.ai/openapi.json): `balance` in USD; with the key's
/// `account:usage` permission also `accountBalance {total, tier, paid}`, where `tier` is the Quest balance (0 while
/// locked). Every request needs a positive balance, and without Quest balance requests are charged to the paid
/// balance, so the Quest balance is what gates free use. A key with its own budget sees that budget in `balance`.
fn pollinations(v: &Value, _now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    if let Some(a) = v.get("accountBalance").filter(|a| a.is_object()) {
        let mut out = vec![item("Quest 余额", "usd", field(a, "/tier")?, None, None, true)];
        if let Some(paid) = a.get("paid").and_then(number) {
            out.push(item("付费余额", "usd", paid, None, None, false));
        }
        return Ok(out);
    }
    Ok(vec![item("Key 预算余额", "usd", field(v, "/balance")?, None, None, true)])
}

/// Dahl `GET /tokens/current` (https://inference.dahl.global/docs/tokens/): tokens left on this key, not on the
/// account pool (a new key has 0 until tokens are allocated to it); `{"available_tokens": n}` as Dahl's own chat app
/// reads it. A request needs the prompt plus `max_tokens` (8192 when unset) on the key, otherwise 402.
fn dahl(v: &Value, _now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    Ok(vec![item("Key 剩余", "tokens", field(v, "/available_tokens")?, None, None, true)])
}

/// Synap `GET /api/account/free-tier` (https://synap402.com/free.html: "These terms are read live from
/// /api/account/free-tier, the same settings the gateway enforces"): public, without the account's own usage.
/// `global.ceilingHit` says the day's free capacity shared by all free accounts is used up until `resetsAt`
/// (00:00 UTC); only that stops the account, `usedFraction` is shown as a percentage.
fn synap(v: &Value, now: DateTime<Utc>) -> anyhow::Result<Vec<Remote>> {
    let g = v.get("global").ok_or_else(|| anyhow::anyhow!("返回里没有 global"))?;
    let hit = g.get("ceilingHit").and_then(Value::as_bool).ok_or_else(|| anyhow::anyhow!("返回里没有 global.ceilingHit"))?;
    let used = g.get("usedFraction").and_then(number).unwrap_or(0.0).clamp(0.0, 1.0);
    let left = if hit { 0.0 } else { ((1.0 - used) * 100.0).max(0.1) };
    let resets = time(v.get("resetsAt")).or_else(|| Some(next_utc_midnight(now)));
    Ok(vec![item("全站今日免费容量", "percent", left, None, resets, true)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn r(left: f64, limit: Option<f64>, gates_free: bool) -> Remote {
        item("x", "usd", left, limit, None, gates_free)
    }

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 6, 12, 30, 0).unwrap()
    }

    #[test]
    fn endpoint_stays_on_the_api_domain() {
        assert_eq!(endpoint("GET https://openrouter.ai/api/v1/key", "https://openrouter.ai/api/v1").unwrap(), "https://openrouter.ai/api/v1/key");
        assert_eq!(endpoint("/api/v1/usage", "https://www.zerolimitai.com/api/v1").unwrap(), "https://www.zerolimitai.com/api/v1/usage");
        assert_eq!(endpoint("https://inference.dahl.global/tokens/current", "https://inference.dahl.global/v1").unwrap(), "https://inference.dahl.global/tokens/current");
        assert!(endpoint("GET https://evil.example/key", "https://openrouter.ai/api/v1").is_err());
        assert!(endpoint("http://openrouter.ai/api/v1/key", "https://openrouter.ai/api/v1").is_err());
    }

    #[test]
    fn exhausted_uses_the_margin_and_ignores_paid_balances() {
        assert!(exhausted(&[r(0.6, Some(5.0), true)], 0.9).is_none());
        assert!(exhausted(&[r(0.5, Some(5.0), true)], 0.9).is_some()); // 90 % of 5 used
        assert!(exhausted(&[r(1.0, None, true)], 0.9).is_none());
        assert!(exhausted(&[r(0.0, None, true)], 0.9).is_some());
        assert!(exhausted(&[r(0.0, Some(5.0), false)], 0.9).is_none()); // a paid balance does not stop free models
    }

    #[test]
    fn openrouter_free_daily_counter() {
        // the OpenAPI example (https://openrouter.ai/docs/openapi/openapi.yaml), trimmed
        let v = json!({"data": {"free_model_daily_requests": {"limit": 50, "remaining": 38, "used": 12}, "is_free_tier": false,
            "limit": 100, "limit_remaining": 74.5, "limit_reset": "monthly", "usage": 25.5}});
        let got = openrouter(&v, now()).unwrap();
        assert_eq!(got[0], item("免费模型今日请求", "requests", 38.0, Some(50.0), Some(Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap()), true));
        assert_eq!(got[1], item("Key 付费额度", "usd", 74.5, Some(100.0), None, false));
        // used past the limit while remaining lags: nothing left; an unlimited key has no paid item
        let v = json!({"data": {"free_model_daily_requests": {"used": 1004, "limit": 1000, "remaining": 2}, "limit": null, "limit_remaining": null}});
        let got = openrouter(&v, now()).unwrap();
        assert_eq!((got.len(), got[0].left), (1, 0.0));
        assert!(openrouter(&json!({"data": {}}), now()).is_err());
    }

    #[test]
    fn vercel_balance_and_token_pass() {
        // https://vercel.com/docs/ai-gateway/sdks-and-apis/rest-api (Check credit balance)
        let v = json!({"balance": "95.50", "token_pass": {"remaining": "12.34", "resets_at": "2026-12-01T00:00:00.000Z"}, "total_used": "4.50"});
        let got = vercel_ai_gateway(&v, now()).unwrap();
        assert_eq!((got[0].left, got[0].gates_free), (95.5, false)); // a Token Pass with credit keeps requests going
        assert_eq!(got[1], item("Token Pass", "usd", 12.34, None, Some(Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap()), false));
        let got = vercel_ai_gateway(&json!({"balance": "0", "token_pass": null, "total_used": "5"}), now()).unwrap();
        assert_eq!(got.len(), 1);
        assert!(exhausted(&got, 0.9).is_some());
    }

    #[test]
    fn bazaarlink_balance_never_pauses() {
        // https://bazaarlink.ai/docs/api-reference (GET /v1/key), trimmed
        let v = json!({"data": {"label": "team-management", "limit": null, "limit_remaining": 81.58, "is_free_tier": false, "requests_daily": 9}});
        let got = bazaarlink(&v, now()).unwrap();
        assert_eq!(got, vec![item("可用余额", "usd", 81.58, None, None, false)]);
        assert!(exhausted(&bazaarlink(&json!({"data": {"limit_remaining": 0}}), now()).unwrap(), 0.9).is_none());
    }

    #[test]
    fn zerolimitai_daily_calls() {
        // https://www.zerolimitai.com/docs/api (GET /usage)
        let v = json!({"today": {"used": 42, "limit": 2000, "remaining": 1958, "resets_at": "2026-09-20T00:00:00.000Z"},
            "month": {"requests": 1204, "tokens_in": 892400, "tokens_out": 412100}, "plan": "LIFETIMEPRO"});
        let got = zerolimitai(&v, now()).unwrap();
        assert_eq!(got, vec![item("今日调用", "requests", 1958.0, Some(2000.0), Some(Utc.with_ymd_and_hms(2026, 9, 20, 0, 0, 0).unwrap()), true)]);
    }

    #[test]
    fn pollinations_quest_balance_gates() {
        // shapes from pollinations/pollinations enter.pollinations.ai/test/account-balance.test.ts
        let got = pollinations(&json!({"balance": 35.75, "accountBalance": {"total": 35.75, "tier": 10.5, "paid": 25.25}}), now()).unwrap();
        assert_eq!(got, vec![item("Quest 余额", "usd", 10.5, None, None, true), item("付费余额", "usd", 25.25, None, None, false)]);
        // Quest balance locked: free use stops even with paid balance left
        let locked = json!({"balance": 25.25, "accountBalance": {"total": 25.25, "tier": 0, "paid": 25.25, "heldTier": 10.5, "questPollenRestricted": true}});
        assert!(exhausted(&pollinations(&locked, now()).unwrap(), 0.9).is_some());
        // a budgeted key without the usage permission sees its own budget (OpenAPI example)
        assert_eq!(pollinations(&json!({"balance": 42.5}), now()).unwrap(), vec![item("Key 预算余额", "usd", 42.5, None, None, true)]);
    }

    #[test]
    fn dahl_tokens_on_the_key() {
        assert_eq!(dahl(&json!({"available_tokens": 100000000}), now()).unwrap(), vec![item("Key 剩余", "tokens", 1e8, None, None, true)]);
        assert!(exhausted(&dahl(&json!({"available_tokens": 0}), now()).unwrap(), 0.9).is_some());
    }

    #[test]
    fn synap_global_ceiling() {
        // live answer of https://synap402.com/api/account/free-tier on 2026-12-06, trimmed
        let v = json!({"live": true, "model": "qwen3-coder-30b", "perAccountDailyTokens": 100000, "perAccountDailyRequests": 50,
            "resetsAt": "2026-12-07T00:00:00.000Z", "global": {"ceilingHit": false, "ceilingHitAt": null, "usedFraction": 0.19}});
        let got = synap(&v, now()).unwrap();
        assert!((got[0].left - 81.0).abs() < 1e-9);
        assert!(exhausted(&got, 0.9).is_none());
        let mut hit = v.clone();
        hit["global"]["ceilingHit"] = json!(true);
        let got = synap(&hit, now()).unwrap();
        assert_eq!((got[0].left, got[0].resets_at), (0.0, Some(Utc.with_ymd_and_hms(2026, 12, 7, 0, 0, 0).unwrap())));
        assert!(exhausted(&got, 0.9).is_some());
    }
}

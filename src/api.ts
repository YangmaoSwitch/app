import { invoke as tauriInvoke } from "@tauri-apps/api/core";

/** Outside Tauri (plain browser preview) use local sample data, so the UI can be reviewed in a browser.
 *  The sample data is only bundled in dev (`npm run dev`) and preview builds (`npm run build:preview`);
 *  the app's production build leaves it out. */
export const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
async function invoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (inTauri) return tauriInvoke<T>(cmd, args);
  // a literal condition, so the production build drops this branch and the sample data with it
  if (import.meta.env.DEV || import.meta.env.VITE_PREVIEW_DATA === "1") {
    const { mockInvoke } = await import("./preview");
    return (await mockInvoke(cmd, args)) as T;
  }
  throw new Error("只能在羊毛switch 桌面端里运行");
}

export interface Quota {
  unit: string;
  amount: number | null;
  period: string;
  reset?: string;
  scope: string;
  models?: string;
  condition?: string;
  expires_days?: number;
  ended?: string;
  new_users?: boolean;
  note?: string;
  evidence: string;
}

export interface Provider {
  id: string;
  name: string;
  name_zh?: string;
  homepage: string;
  region: "global" | "cn";
  api_usable: boolean;
  status: string;
  last_verified: string;
  ends?: string | null;
  ended?: string | null;
  summary?: string;
  api?: { protocol: string[]; base_url: string; anthropic_base_url?: string | null; free_models?: string[]; free_model_rule?: string; models?: string[]; models_url?: string; models_access?: "free" | "quota" };
  signup: { url: string; requires: string[]; regions_blocked?: string[]; notes?: string };
  quotas: Quota[];
  overage: "blocked" | "auto_paid" | "manual" | "unknown";
  onboarding: { level: "L1" | "L2" | "L3"; key_page?: string; key_pattern?: string; oauth?: unknown };
  terms?: { point: string; url: string }[];
  tags: string[];
}

export interface Catalog {
  version: number;
  generated_at?: string;
  providers: Provider[];
}

export interface Account {
  id: string;
  provider_id: string;
  label: string;
  base_url: string;
  enabled: boolean;
  margin: number;
  added_at: string;
  models: string[];
  model_suffix?: string | null;
  anthropic_base_url?: string | null;
}

export interface GatewayInfo {
  running: boolean;
  base_url: string | null;
  port: number;
  api_key: string;
  error: string | null;
}

export interface ModelEntry {
  id: string;
  accounts: string[];
}

export interface LimitUsage {
  label: string;
  unit: "requests" | "tokens";
  used: number;
  cap: number;
  amount: number;
  resets_at: string | null;
}

export interface AccountUsage {
  account_id: string;
  label: string;
  enabled: boolean;
  blocked_until: string | null;
  blocked_reason: string | null;
  limits: LimitUsage[];
  today_requests: number;
  today_tokens: number;
  /** what the provider itself last reported, for providers whose quota endpoint the app can read */
  remote?: RemoteStatus | null;
  /** whether the app can read this account's provider quota endpoint at all */
  remote_supported?: boolean;
}

/** One amount a provider reports for the account. */
export interface Remote {
  label: string;
  unit: string;
  left: number;
  limit: number | null;
  resets_at: string | null;
  /** running out stops the free usage sent to this account (then the account is paused) */
  gates_free: boolean;
}

export interface RemoteStatus {
  checked_at: string;
  items: Remote[];
  error: string | null;
}

export interface SquareModel {
  id: string;
  /** merge key of the catalog build (same model across platforms) */
  key?: string;
  name: string;
  vendor: string | null;
  description: string;
  context_length: number | null;
  input_modalities: string[];
  tools: boolean | null;
  reasoning: boolean | null;
  created: string | null;
  hugging_face_id: string | null;
  description_source: string | null;
  offers: Offer[];
  /** popularity score: OpenRouter daily tokens, number of free platforms, recency */
  heat?: number;
  openrouter_tokens_day?: number | null;
  /** open-weight downloads on ModelScope */
  downloads?: number | null;
}

/** free = free model, quota = counted against the platform's free quota/credits, paid = paid only,
 *  account = not in the catalog data but listed by one of your own accounts. */
export type Access = "free" | "quota" | "paid" | "account";
export interface Price {
  input: number;
  output: number;
}
export interface Offer {
  provider: string;
  model: string;
  access?: Access;
  /** USD per million tokens */
  price?: Price | null;
  /** first day this free / free-quota offer was seen (YYYY-MM-DD) */
  since?: string;
}
export interface ProviderModels {
  /** ranking score (see the catalog build) */
  score?: number;
  verified?: boolean;
  total: number;
  free: number;
  quota: number;
  paid: number;
  models: { model: string; access: "free" | "quota" | "paid"; price: Price | null }[];
}
/** "$0.45 / $1.34" per million input / output tokens */
export const priceText = (p?: Price | null) => (p ? `$${+p.input.toFixed(3)} / $${+p.output.toFixed(3)}` : "");

/** Normalized model name used to match the same model across platforms.
 *  Must stay identical to `model_key` in the catalog's scripts/build_models.py. */
export function modelKey(id: string): string {
  const last = id.split("/").pop() ?? id;
  return last
    .split(":")[0]
    .toLowerCase()
    .replace(/[\s_.]+/g, "-")
    .replace(/-(free|ga)$/, "")
    .replace(/-(free|ga)(?=-\d{6}$)/, "")
    .replace(/-\d{6}$/, ""); // date stamp such as doubao-seed-2-1-pro-260628
}

/** Every key a square model is known by: its merge key from the catalog build, its id and each offer's model id. */
export function squareKeys(m: SquareModel): string[] {
  return Array.from(new Set([m.key, modelKey(m.id), ...m.offers.map((o) => modelKey(o.model))].filter((k): k is string => !!k)));
}

export interface AppInfo {
  version: string;
  commit: string;
  bundled_data: string | null;
}

export interface ModelSquare {
  generated_at: string;
  /** offers dated on this day were already listed when tracking started */
  baseline?: string;
  providers?: Record<string, ProviderModels>;
  models: SquareModel[];
}

export interface UsageRow {
  account_id: string;
  ts: number;
  model: string | null;
  status: number | null;
  prompt_tokens: number;
  completion_tokens: number;
}

export interface AccountUser {
  id: number;
  email: string | null;
  github_login: string | null;
  name: string | null;
  admin: boolean;
}
export interface AccountStatus {
  available: boolean;
  github: boolean;
  user: AccountUser | null;
}
export type SubmissionKind = "correction" | "new_provider" | "new_model" | "other";
export interface NewSubmission {
  kind: SubmissionKind;
  target?: string | null;
  title: string;
  body: string;
  evidence_url?: string | null;
  page_url?: string | null;
  lang: "zh" | "en";
}
export interface Submission extends NewSubmission {
  id: number;
  status: "open" | "accepted" | "rejected" | "done";
  admin_note: string | null;
  created_at: number;
  updated_at: number;
}
/** Where users without an account can still submit (needs a GitHub account). */
export const GITHUB_SUBMIT = "https://github.com/YangmaoSwitch/catalog/issues/new/choose";

export const api = {
  accountStatus: () => invoke<AccountStatus>("account_status"),
  accountSendCode: (email: string) => invoke<{ resend_after?: number }>("account_send_code", { email, lang: "zh" }),
  accountVerify: (email: string, code: string) => invoke<AccountUser>("account_verify", { email, code }),
  accountGithub: () => invoke<AccountUser>("account_github"),
  accountLogout: () => invoke<void>("account_logout"),
  submit: (entry: NewSubmission) => invoke<Submission>("submit_entry", { entry }),
  mySubmissions: () => invoke<Submission[]>("my_submissions"),
  modelSquare: (refresh = false) => invoke<ModelSquare>("get_model_square", { refresh }),
  recentRequests: (limit = 100) => invoke<UsageRow[]>("recent_requests", { limit }),
  hourlyUsage: () => invoke<number[]>("hourly_usage"),
  appInfo: () => invoke<AppInfo>("app_info"),
  catalog: (refresh = false) => invoke<Catalog>("get_catalog", { refresh }),
  accounts: () => invoke<Account[]>("list_accounts"),
  addAccount: (providerId: string, key: string, baseUrl?: string) =>
    invoke<Account>("add_account", { providerId, key, baseUrl: baseUrl || null }),
  removeAccount: (id: string) => invoke<void>("remove_account", { id }),
  setEnabled: (id: string, enabled: boolean) => invoke<void>("set_enabled", { id, enabled }),
  setMargin: (id: string, margin: number) => invoke<void>("set_margin", { id, margin }),
  testAccount: (id: string) => invoke<string>("test_account", { id }),
  usage: () => invoke<AccountUsage[]>("usage"),
  checkRemote: (id: string) => invoke<RemoteStatus | null>("check_remote", { id }),
  gateway: () => invoke<GatewayInfo>("gateway_info"),
  setPort: (port: number) => invoke<GatewayInfo>("set_port", { port }),
  setApiKey: (key: string | null) => invoke<GatewayInfo>("set_api_key", { key }),
  models: () => invoke<ModelEntry[]>("list_models"),
  routedModels: () => invoke<ModelEntry[]>("routed_models"),
  refreshModels: (id: string) => invoke<number>("refresh_models", { id }),
  moveAccount: (id: string, delta: number) => invoke<void>("move_account", { id, delta }),
  connectOpenRouter: () => invoke<Account>("connect_openrouter"),
  openUrl: (url: string) => invoke<void>("open_url", { url }),
};

const UNIT: Record<string, string> = {
  requests: "次",
  tokens: "tokens",
  input_tokens: "输入 tokens",
  output_tokens: "输出 tokens",
  credits: "额度",
  points: "积分",
  neurons: "Neurons",
  usd: "美元",
  cny: "元",
  percent: "%",
};
/** Unit name as shown after a number. */
export const unitName = (u: string) => UNIT[u] ?? u;
const PERIOD: Record<string, string> = {
  second: "每秒",
  minute: "每分钟",
  hour: "每小时",
  day: "每天",
  week: "每周",
  month: "每月",
  "one-time": "一次性",
};
export const REQUIRES: Record<string, string> = {
  email: "邮箱",
  phone: "手机号",
  phone_cn: "大陆手机号",
  card: "信用卡",
  real_name: "实名",
  company: "企业认证",
  github: "GitHub 账号",
  google: "Google 账号",
  cloud_account: "云账号",
  qq: "QQ 号",
};
export const OVERAGE: Record<string, string> = {
  blocked: "用完即停",
  auto_paid: "用完自动转付费",
  manual: "需手动开通付费",
  unknown: "未知",
};

const PER: Record<string, string> = { second: "秒", minute: "分钟", hour: "小时", day: "天", week: "周", month: "月", "one-time": "一次性" };

/** Split a quota into a big number and a small unit line, e.g. {num: "50", unit: "次 / 天"}. */
export function quotaParts(q: Quota): { num: string; unit: string } {
  const unit = UNIT[q.unit] ?? q.unit;
  const per = q.period === "one-time" ? "一次性" : `${unit} / ${PER[q.period] ?? q.period}`;
  if (q.amount == null) return { num: "—", unit: q.period === "one-time" ? unit : `${unit} / ${PER[q.period] ?? q.period}` };
  const n = q.amount >= 1e8 ? `${q.amount / 1e8}亿` : q.amount >= 1e4 ? `${q.amount / 1e4}万` : q.amount.toLocaleString("zh-CN");
  return { num: n, unit: q.period === "one-time" ? `${unit} · ${per}` : per };
}

/** Short form for list rows, e.g. "每天 50 次". */
export function quotaShort(q: Quota): string {
  const period = PERIOD[q.period] ?? q.period;
  const unit = UNIT[q.unit] ?? q.unit;
  if (q.amount == null) return `${period}限额见平台`;
  const n = q.amount >= 10000 ? `${(q.amount / 10000).toLocaleString("zh-CN")} 万` : q.amount.toLocaleString("zh-CN");
  return `${period} ${n} ${unit}`;
}

/** Offers only for new users: flagged in the data, or conditions like "注册 14 天内". */
export function isNewUser(q: Quota): boolean {
  return !!q.new_users || /注册.{0,8}(天|日|月)内|新用户|新注册|新账号|首次注册|新人/.test(q.condition ?? "");
}

/** What happens when the free allowance runs out, and whether it comes back. */
export function overageText(p: Provider): string {
  const base = OVERAGE[p.overage] ?? p.overage;
  const live = (p.quotas ?? []).filter((q) => !q.ended);
  const order = ["hour", "day", "week", "month"];
  const lasting = live.filter((q) => order.includes(q.period) && !isNewUser(q)).map((q) => q.period);
  if (lasting.length) {
    const r = lasting.sort((a, b) => order.indexOf(a) - order.indexOf(b))[0];
    return `${base}，${{ hour: "每小时", day: "每日", week: "每周", month: "每月" }[r]}刷新`;
  }
  if (live.length && live.some((q) => q.period === "one-time" || isNewUser(q))) return `${base}，不再补充`;
  return base;
}

export function quotaText(q: Quota): string {
  const period = PERIOD[q.period] ?? q.period;
  const unit = UNIT[q.unit] ?? q.unit;
  const parts = [
    q.amount == null ? `${period}有上限（按${unit}计，数值见平台页面）` : `${period} ${q.amount.toLocaleString("zh-CN")} ${unit}`,
  ];
  if (q.models) parts.push(q.models);
  if (q.condition) parts.push(q.condition);
  if (q.reset && q.reset !== "rolling") parts.push(`${q.reset} 重置`);
  if (q.expires_days) parts.push(`${q.expires_days} 天有效`);
  if (q.ended) parts.push(`已于 ${q.ended} 下线`);
  if (isNewUser(q)) parts.unshift("新用户活动");
  return parts.join(" · ");
}

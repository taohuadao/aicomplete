//! AI 内联补全插件（OpenIDEA）：DeepSeek / 通义千问 / 任意 OpenAI 兼容后端。
//!
//! 补全走各家自己的「前缀 + 后缀 → 中间那段」接口，也就是 FIM：
//!
//! | 服务商 | 端点 | prompt 形态 | 返回 |
//! | --- | --- | --- | --- |
//! | DeepSeek | `POST /beta/completions` | `prompt` 与 `suffix` 两个字段 | `choices[0].text` |
//! | 通义千问（百炼） | `POST /compatible-mode/v1/completions` | 拼成 `<\|fim_prefix\|>…<\|fim_suffix\|>…<\|fim_middle\|>` | `choices[0].text` |
//! | 自定义（vLLM / Ollama / OpenAI） | `POST {base}/completions` | `prompt` 与 `suffix` 两个字段 | `choices[0].text` |
//!
//! 状态栏那一项同时是仪表盘和控制面板：
//! - 平时只显示图标，补全进行中是「…」，刚成功是「✓」，失败是「✕」，关闭是「off」；
//! - 点开是菜单：开关、检查连接与余额、看详情、打开设置；
//! - tooltip 里写着当前服务商、模型、连接情况和失败原因。
//!
//! 其他要点：
//! - 只在「值得补」的位置发请求（行尾、或光标后只剩闭合符号），避免在标识符
//!   中间乱猜。
//! - Key 由 IDE 存钥匙串，插件只写 `{{secret:…}}` 占位符，代码里永远看不到明文；
//!   并且只在确认过的主机上才带 Key。
//! - 用户继续输入时 IDE 会取消请求（`Error::Cancelled`），这种情况静默处理。

use openidea_plugin::host::{self, storage};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::text::offset;
use openidea_plugin::{
    Context, Error, Event, HttpRequest, Invocation, LogLevel, NotificationLevel, Plugin, Position,
    StatusItem, StatusMenuEntry, register_plugin,
};
use serde_json::{Value, json};

const DEEPSEEK_BASE: &str = "https://api.deepseek.com/beta";
const DEEPSEEK_MODEL: &str = "deepseek-chat";
const QWEN_BASE: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
const QWEN_MODEL: &str = "qwen2.5-coder-32b-instruct";

const DEEPSEEK_SECRET: &str = "deepseek-key";
const QWEN_SECRET: &str = "qwen-key";
const CUSTOM_SECRET: &str = "custom-key";

/// 状态栏项的 id，必须与 plugin.toml 里 `[[contributes.statusBar]]` 一致。
const STATUS_ID: &str = "status";
/// `host::schedule` 用的定时器 id（启动后延迟探测连接）。
const PROBE_TIMER: &str = "probe";

const DEFAULT_CONTEXT: usize = 4000;
const DEFAULT_MAX_TOKENS: u32 = 128;
/// 单条补全的字符上限，防模型跑飞。
const MAX_INSERT_CHARS: usize = 600;
const TIMEOUT_MS: u32 = 8000;
/// 光标后仍是这些字符时才算「行尾」，可以补全。
const TRAILING_OK: &str = ")]}>;,'\"` \t";
/// Qwen 的 FIM 特殊 token，出现在补全结果里就必须截断。
const FIM_MARKERS: [&str; 5] = [
    "<|fim_pad|>",
    "<|endoftext|>",
    "<|fim_middle|>",
    "<|fim_prefix|>",
    "<|fim_suffix|>",
];

/// 各家 FIM 的报文形态。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Proto {
    /// `prompt` / `suffix` 两个字段分开传：DeepSeek、OpenAI、vLLM、Ollama。
    Fields,
    /// 拼成一个带特殊 token 的 prompt：通义千问（百炼）。
    FimTokens,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    DeepSeek,
    Qwen,
    Custom,
}

impl Kind {
    /// 设置页 / 菜单参数里用的 id。
    fn id(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::Qwen => "qwen",
            Self::Custom => "custom",
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "qwen" => Self::Qwen,
            "custom" => Self::Custom,
            _ => Self::DeepSeek,
        }
    }

    /// 菜单里按这个顺序列。
    const ALL: [Self; 3] = [Self::DeepSeek, Self::Qwen, Self::Custom];
}

/// 设置页里选的服务商，原样返回（可能是空串或旧值）。
fn settings_provider() -> String {
    host::setting_string("provider").unwrap_or_default().trim().to_owned()
}

/// 状态栏菜单里临时选的接口，只有设置页没被改过时才生效。
///
/// 存的是「选了谁 | 当时的设置值」：两边对不上，说明用户后来又动过设置页，
/// 这次就以设置页为准（不需要订阅设置变更事件，读写 storage 就能判断）。
pub(crate) fn pick_override(raw: Option<&str>, settings: &str) -> Option<Kind> {
    let (kind, seen) = raw?.split_once('|')?;
    (seen == settings).then(|| Kind::from_id(kind))
}

/// 当前生效的服务商：菜单里选的优先，否则听设置页的。
fn effective_provider() -> Kind {
    let settings = settings_provider();
    let raw = storage::get("provider-override").ok().flatten();
    pick_override(raw.as_deref(), &settings).unwrap_or_else(|| Kind::from_id(&settings))
}

/// 一个后端：端点、模型、Key、报文形态，全部来自设置页。
struct Backend {
    kind: Kind,
    label: &'static str,
    base: String,
    model: String,
    secret: &'static str,
    proto: Proto,
    /// 是否往这个端点发送 Key。
    send_key: bool,
}

impl Backend {
    /// 当前生效的后端：状态栏菜单切过的优先，其次是设置页的选择；改过设置页就以它为准。
    fn current() -> Self {
        Self::of(effective_provider())
    }

    /// 某个后端自己的配置，与「当前选的是谁」无关，菜单要一个个问「你能不能用」。
    fn of(kind: Kind) -> Self {
        let s = |key: &str, default: &str| {
            host::setting_string(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_owned())
        };
        let b = |key: &str, default: bool| host::setting_bool(key).unwrap_or(default);

        match kind {
            Kind::Qwen => Self {
                kind,
                label: "通义千问",
                base: normalize_endpoint(&s("endpointQwen", QWEN_BASE)),
                model: s("modelQwen", QWEN_MODEL),
                secret: QWEN_SECRET,
                proto: Proto::FimTokens,
                send_key: true,
            },
            Kind::Custom => Self {
                kind,
                label: "自定义",
                base: normalize_endpoint(&s("endpointCustom", "")),
                model: s("modelCustom", ""),
                secret: CUSTOM_SECRET,
                proto: Proto::Fields,
                send_key: b("customUseKey", false),
            },
            Kind::DeepSeek => Self {
                kind,
                label: "DeepSeek",
                base: DEEPSEEK_BASE.to_owned(),
                model: s("modelDeepSeek", DEEPSEEK_MODEL),
                secret: DEEPSEEK_SECRET,
                proto: Proto::Fields,
                send_key: true,
            },
        }
    }

    /// 配置齐了、现在就能发请求。
    fn ready(&self) -> bool {
        self.usable() && self.key_ready()
    }

    /// 填了这个 Key 才能用（本地端点可以不要 Key）。
    fn needs_key(&self) -> bool {
        self.send_key
    }

    fn key_ready(&self) -> bool {
        !self.needs_key() || host::secret_is_set(self.secret)
    }

    fn usable(&self) -> bool {
        self.base.starts_with("http://") || self.base.starts_with("https://")
    }

    fn completion_url(&self) -> String {
        format!("{}/completions", self.base.trim_end_matches('/'))
    }

    /// 组装一次 FIM 请求的 (url, body)。
    fn request(&self, prefix: &str, suffix: &str, c: &Config) -> (String, String) {
        let mut stop: Vec<&str> = Vec::new();
        if c.stop_blank {
            stop.push("\n\n");
        }
        if self.proto == Proto::FimTokens {
            // 千问自己用这些 token 收尾，漏了会把模板也补出来。
            stop.extend_from_slice(&["<|fim_pad|>", "<|endoftext|>", "<|fim_middle|>"]);
        }

        let mut body = match self.proto {
            Proto::Fields => json!({
                "model": self.model,
                "prompt": prefix,
                "suffix": suffix,
                "max_tokens": c.max_tokens,
                "temperature": 0,
            }),
            Proto::FimTokens => json!({
                "model": self.model,
                "prompt": format!("<|fim_prefix|>{prefix}<|fim_suffix|>{suffix}<|fim_middle|>"),
                "max_tokens": c.max_tokens,
                "temperature": 0,
            }),
        };
        if !stop.is_empty() {
            body["stop"] = json!(stop);
        }
        (self.completion_url(), body.to_string())
    }

    /// 探活：DeepSeek 查余额（免费），千问发一个 1 token 的补全，自定义查 /models。
    fn probe_request(&self) -> (String, String, Option<String>) {
        match self.kind {
            Kind::DeepSeek => ("GET".into(), "https://api.deepseek.com/user/balance".into(), None),
            Kind::Qwen => (
                "POST".into(),
                self.completion_url(),
                Some(
                    json!({
                        "model": self.model,
                        "prompt": "<|fim_prefix|>\n<|fim_suffix|><|fim_middle|>",
                        "max_tokens": 1,
                    })
                    .to_string(),
                ),
            ),
            Kind::Custom => {
                let base = self.base.trim_end_matches('/').trim_end_matches("/completions");
                ("GET".into(), format!("{base}/models"), None)
            }
        }
    }
}

/// 运行期配置。
pub(crate) struct Config {
    backend: Backend,
    max_tokens: u32,
    context: usize,
    stop_blank: bool,
    skip_plain: bool,
    auto_check: bool,
    enabled: bool,
}

impl Config {
    fn load() -> Self {
        let n = |key: &str, default: f64| host::setting_number(key).unwrap_or(default);
        let b = |key: &str, default: bool| host::setting_bool(key).unwrap_or(default);
        // 设置页的开关关掉，或者状态栏菜单临时关掉，都算关。
        let toggled_off = storage::get("toggle").ok().flatten().as_deref() == Some("off");
        Self {
            backend: Backend::current(),
            max_tokens: n("maxTokens", DEFAULT_MAX_TOKENS as f64).clamp(16.0, 512.0) as u32,
            context: n("contextChars", DEFAULT_CONTEXT as f64).clamp(500.0, 8000.0) as usize,
            stop_blank: b("stopAtBlankLine", true),
            skip_plain: b("skipPlainText", true),
            auto_check: b("autoCheck", true),
            enabled: b("enabled", true) && !toggled_off,
        }
    }
}

/// 状态栏的六种表情。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// 关掉了。
    Off,
    /// 还没填 Key / 端点没配。
    NoKey,
    /// 就绪，等着下一次输入。
    Ready,
    /// 正在等服务商回话。
    Working,
    /// 最近一次请求成功（或连接检查成功）。
    Ok,
    /// 最近一次失败，`detail` 里是原因。
    Fail,
}

#[derive(Default)]
pub struct AiCompletion {
    /// 当前状态；`None` 表示还没渲染过。
    phase: Option<Phase>,
    /// 状态栏 tooltip / 菜单里的细节：失败原因、补全次数等。
    detail: String,
    /// 失败的一句话原因（「没有网络权限」「Key 无效」），菜单里只放得下这个。
    reason: String,
    /// 最近一次查到的余额，例如 `CNY 42.00`（只有 DeepSeek 有）。
    balance: Option<String>,
    /// 本次会话补全成功的次数。
    calls: u32,
    /// 上一次失败的原因，避免每个键都写一行日志。
    last_error: Option<String>,
    /// 上一次给用户看的提示，避免反复弹气泡。
    last_notice: Option<String>,
}

/// 去掉尾斜杠和多余的 `/completions`，别的一概不动。
pub fn normalize_endpoint(raw: &str) -> String {
    let url = raw.trim().trim_end_matches('/');
    url.strip_suffix("/completions").unwrap_or(url).trim_end_matches('/').to_owned()
}

/// 只对确认过的主机发 Key，避免被相似域名骗走。
pub(crate) fn host_is_trusted(url: &str, kind: Kind) -> bool {
    if let Some(rest) = url.strip_prefix("https://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.split(':').next().unwrap_or(authority);
        return match kind {
            Kind::DeepSeek => host == "api.deepseek.com",
            Kind::Qwen => host == "dashscope.aliyuncs.com" || host.ends_with(".aliyuncs.com"),
            Kind::Custom => true,
        };
    }
    let Some(rest) = url.strip_prefix("http://") else { return false };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    // 明文 HTTP 只对回环地址放行；自定义端点的 Key 由用户自己决定要不要发。
    matches!(host, "localhost" | "127.0.0.1" | "::1") && kind == Kind::Custom
}

/// 从 `/user/balance` 的响应里取「币种 余额」。
pub fn parse_balance(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let info = v.get("balance_infos")?.get(0)?;
    let currency = info.get("currency")?.as_str()?;
    let total = info.get("total_balance")?.as_str()?;
    Some(format!("{currency} {total}"))
}

/// 模型返回的文本要不要？顺手清掉模型爱加的东西。
pub fn clean(text: &str) -> String {
    let mut out = text.trim_end().to_owned();

    // ```cpp ... ``` 围栏
    if let Some(rest) = out.strip_prefix("```") {
        let body = rest.split_once('\n').map_or("", |(_, b)| b);
        out = body.trim_end().trim_end_matches("```").trim_end().to_owned();
    }
    // 千问可能把模板剩下的特殊 token 也吐出来。
    if let Some(idx) = FIM_MARKERS.iter().filter_map(|m| out.find(m)).min() {
        out.truncate(idx);
        out = out.trim_end().to_owned();
    }
    if out.chars().count() > MAX_INSERT_CHARS {
        out = out.chars().take(MAX_INSERT_CHARS).collect();
    }
    out
}

/// 组装 FIM 请求；不在可补全位置时返回 `None`。
pub(crate) fn request_body(doc: &Document, at: Position, c: &Config) -> Option<(String, String)> {
    let at = offset(&doc.text, at)?;
    let (before, after) = doc.text.split_at(at);

    // 光标后这一行还有实际代码，说明在行中间，不猜。
    let rest_of_line = after.split('\n').next().unwrap_or("");
    if !rest_of_line.chars().all(|ch| TRAILING_OK.contains(ch)) {
        return None;
    }

    Some(c.backend.request(tail(before, c.context), head(after, (c.context / 3).max(200)), c))
}

/// 从 completions 响应里取出 `choices[0].text`。
pub fn suggestion(response: &str) -> Option<String> {
    let v: Value = serde_json::from_str(response).ok()?;
    let text = v.get("choices")?.get(0)?.get("text")?.as_str()?;
    let cleaned = clean(text);
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// 请求失败时告诉用户「为什么 + 怎么办」。
pub fn advice(status: Option<u16>, body: &str, label: &str, model: &str, err: Option<&Error>) -> String {
    if let Some(e) = err {
        return match e {
            Error::Denied(perm) => {
                let host = perm.split_once(':').map_or(perm.as_str(), |(_, host)| host);
                format!(
                    "没有访问 {host} 的权限：到 设置 › 插件 › AI 补全 › 查看权限，把 {host} 加进允许的主机。"
                )
            }
            Error::Cancelled => String::new(),
            Error::Failed(m) if m.contains("timed out") => format!("{label} 响应超时，稍后再试。"),
            Error::Failed(m) => format!("无法连接 {label}：{m}"),
            other => format!("请求失败：{other}"),
        };
    }
    let detail = body.chars().take(180).collect::<String>();
    match status {
        Some(401) => format!("{label} 的 API Key 无效，或没填。到 设置 › 插件 › AI 补全 重新填。"),
        Some(402) => format!("{label} 账户余额不足，充值后再试。"),
        Some(403) => format!("{label} 拒绝了这个 Key（403，可能是权限或地域不对）。{detail}"),
        Some(404) => format!("端点不存在（404）。检查端点地址，或换一个模型：{detail}"),
        Some(422) => format!("请求被拒绝（模型 {model} 可能不支持这种补全接口）：{detail}"),
        Some(429) => "请求太频繁被限流，停一下再输入。".into(),
        Some(500 | 502 | 503) => format!("{label} 服务器繁忙，稍后再试。"),
        Some(code) => format!("HTTP {code}：{detail}"),
        None => detail,
    }
}

/// 失败的一句话原因：菜单只有一行的宽度，完整解释在 [`advice`] 里。
pub(crate) fn reason_of(status: Option<u16>, err: Option<&Error>) -> &'static str {
    if let Some(e) = err {
        return match e {
            Error::Denied(_) => "没有网络权限",
            Error::Cancelled => "",
            Error::Failed(m) if m.contains("timed out") => "响应超时",
            Error::Failed(_) => "连不上服务商",
            _ => "请求失败",
        };
    }
    match status {
        Some(401) => "Key 无效",
        Some(402) => "余额不足",
        Some(403) => "Key 被拒绝",
        Some(404) => "端点不存在",
        Some(422) => "模型不支持补全",
        Some(429) => "被限流",
        Some(500..=599) => "服务商忙",
        _ => "请求失败",
    }
}

/// 菜单里的 Header 只能占一行：压掉换行和多余空白，太长就截断。
pub(crate) fn cap(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut out: String = line.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn tail(s: &str, max: usize) -> &str {
    if s.chars().count() <= max {
        return s;
    }
    let skip = s.chars().count() - max;
    let idx = s.char_indices().nth(skip).map_or(0, |(i, _)| i);
    &s[idx..]
}

fn head(s: &str, max: usize) -> &str {
    s.char_indices().nth(max).map_or(s, |(i, _)| &s[..i])
}

fn action(label: &str, command: &str) -> StatusMenuEntry {
    StatusMenuEntry::action(label, command)
}

/// 带参数的菜单项：参数会原样传给命令的 `arg`。
fn action_arg(label: impl Into<String>, command: &str, argument: &str) -> StatusMenuEntry {
    StatusMenuEntry::action(label, command).with_argument(argument)
}

impl AiCompletion {
    /// 状态栏上那个表情。
    fn face(&self) -> (&'static str, String) {
        let c = Config::load();
        let b = &c.backend;
        match self.phase.unwrap_or(Phase::Ready) {
            Phase::Off => ("off", "AI 补全已关闭".into()),
            Phase::NoKey => ("!", format!("{} 还没配好（Key 或端点）", b.label)),
            Phase::Ready => ("", format!("{} 就绪 · {}", b.label, b.model)),
            Phase::Working => ("…", format!("正在向 {} 请求补全", b.label)),
            Phase::Ok => ("✓", self.status_line(&c)),
            // tooltip 可以长一点：短原因 + 完整建议都放进去。
            Phase::Fail => ("✕", format!("未连接（{}）｜{}", self.short(), self.detail)),
        }
    }

    /// 菜单 / 状态栏能放下的那句原因。
    fn short(&self) -> &str {
        if self.reason.is_empty() {
            "请求失败"
        } else {
            &self.reason
        }
    }

    fn status_line(&self, c: &Config) -> String {
        let b = &c.backend;
        match self.phase.unwrap_or(Phase::Ready) {
            Phase::Off => "状态：已关闭".into(),
            Phase::NoKey => "状态：没配好（Key 或端点）".into(),
            Phase::Ready => format!("就绪 · {} / {}", b.label, b.model),
            Phase::Working => format!("状态：正在请求 {}…", b.label),
            Phase::Ok => match &self.balance {
                Some(bal) => format!("已连接 {} · 余额 {bal}", b.label),
                None => format!("已连接 {}", b.label),
            },
            Phase::Fail => format!("未连接 · {}", self.short()),
        }
    }

    fn menu(&self, c: &Config) -> Vec<StatusMenuEntry> {
        let b = &c.backend;
        let mut menu = vec![
            StatusMenuEntry::Header(cap(&format!("AI 补全 · {}", b.label), 48)),
            StatusMenuEntry::Header(cap(&self.status_line(c), 48)),
            StatusMenuEntry::Separator,
        ];
        menu.extend(self.interfaces(c));
        menu.extend([
            StatusMenuEntry::Separator,
            action(if c.enabled { "关闭补全" } else { "开启补全" }, "toggle"),
            action("检查连接与余额", "check"),
            action("查看状态详情", "status"),
            StatusMenuEntry::Separator,
            action("打开设置…", "open-settings"),
        ]);
        menu
    }

    /// 「选用接口」：只列现在真能用的（Key 填了、端点配了），选哪个就切哪个。
    fn interfaces(&self, c: &Config) -> Vec<StatusMenuEntry> {
        let ready: Vec<Backend> =
            Kind::ALL.into_iter().map(Backend::of).filter(Backend::ready).collect();
        if ready.is_empty() {
            return vec![StatusMenuEntry::Header(cap("还没有可用的接口 · 到设置里填 Key", 48))];
        }
        let mut out = vec![StatusMenuEntry::Header("选用接口".into())];
        let mut current_ready = false;
        for b in ready {
            let is_current = b.kind == c.backend.kind;
            current_ready |= is_current;
            let label = if is_current {
                format!("✓ {} · {}", b.label, b.model)
            } else {
                format!("{} · {}", b.label, b.model)
            };
            out.push(action_arg(cap(&label, 40), "select-provider", b.kind.id()));
        }
        if !current_ready {
            out.push(StatusMenuEntry::Header(cap(
                &format!("{} 还没配好，先选一个", c.backend.label),
                48,
            )));
        }
        out
    }

    /// 把当前状态推到状态栏（图标 + 文字 + tooltip + 菜单）。
    fn render(&self) {
        let (text, tooltip) = self.face();
        let item = StatusItem { text: text.to_owned(), tooltip: Some(tooltip), command: None };
        let menu = self.menu(&Config::load());
        // 旧 IDE 不支持菜单时忽略错误，图标和文字仍然在。
        let _ = host::set_status_item_menu(STATUS_ID, &item, &menu);
    }

    /// 只在真的变了才重画，避免每次按键都去动 UI。
    fn set_phase(&mut self, phase: Phase, detail: impl Into<String>) {
        let detail = detail.into();
        if self.phase == Some(phase) && self.detail == detail {
            return;
        }
        self.phase = Some(phase);
        self.detail = detail;
        self.render();
    }

    /// 按当前设置重算状态栏（改设置、切接口之后用），并且强制重画菜单。
    fn refresh(&mut self) {
        let c = Config::load();
        let (phase, detail) = if !c.enabled {
            (Phase::Off, "已关闭")
        } else if !c.backend.usable() || !c.backend.key_ready() {
            (Phase::NoKey, "没配好（Key 或端点）")
        } else {
            (Phase::Ready, "就绪")
        };
        self.phase = Some(phase);
        self.detail = detail.to_owned();
        self.render();
    }

    /// 记一次失败：短原因上菜单，完整解释留给 tooltip 和「查看状态详情」。
    fn fail(&mut self, status: Option<u16>, err: Option<&Error>, full: String) {
        self.reason = reason_of(status, err).to_owned();
        self.set_phase(Phase::Fail, full);
    }

    fn notice_once(&mut self, message: String) {
        if message.is_empty() || self.last_notice.as_ref() == Some(&message) {
            return;
        }
        host::notify(NotificationLevel::Warning, "AI 补全", &message);
        self.last_notice = Some(message);
    }

    fn log_once(&mut self, message: &str) {
        if self.last_error.as_deref() != Some(message) {
            host::log(LogLevel::Warn, message);
            self.last_error = Some(message.to_owned());
        }
    }

    /// 查一次连接，返回给用户看的一句话。
    fn probe(&mut self) -> Option<String> {
        let c = Config::load();
        let b = &c.backend;
        if !c.enabled {
            self.set_phase(Phase::Off, "已关闭");
            return Some("补全当前是关闭状态。".into());
        }
        if !b.usable() {
            self.set_phase(Phase::NoKey, "端点没填");
            return Some("还没填端点：设置 › 插件 › AI 补全 › 自定义端点。".into());
        }
        if !b.key_ready() {
            self.balance = None;
            self.set_phase(Phase::NoKey, "没填 Key");
            return Some(format!("还没填 {} 的 API Key：设置 › 插件 › AI 补全。", b.label));
        }

        let (method, url, body) = b.probe_request();
        // 网络探测可能超过命令的 5 秒预算，开个任务续命。
        let _task = host::begin_task("检查 AI 补全连接", false);
        let mut req = match &body {
            Some(payload) => {
                HttpRequest::post(&url, payload.clone()).header("Content-Type", "application/json")
            }
            None => HttpRequest::get(&url),
        };
        if method == "GET" {
            req.method = "GET".into();
        }
        if b.needs_key() && host_is_trusted(&b.base, b.kind) {
            req = req.header("Authorization", &format!("Bearer {{{{secret:{}}}}}", b.secret));
        }
        req.timeout_ms = Some(6000);

        match host::fetch(&req) {
            Ok(r) if (200..300).contains(&r.status) => {
                self.balance = parse_balance(&r.text());
                self.last_error = None;
                let line = match &self.balance {
                    Some(bal) => format!("已连接 {}，余额 {bal}", b.label),
                    None => format!("已连接 {}（{}）。", b.label, b.model),
                };
                self.set_phase(Phase::Ok, line.clone());
                Some(line)
            }
            Ok(r) => {
                let text = r.text();
                let msg = advice(Some(r.status), &text, b.label, &b.model, None);
                self.log_once(&format!(
                    "probe HTTP {}: {}",
                    r.status,
                    text.chars().take(200).collect::<String>()
                ));
                self.fail(Some(r.status), None, msg.clone());
                Some(msg)
            }
            Err(e) => {
                let msg = advice(None, "", b.label, &b.model, Some(&e));
                self.log_once(&format!("probe: {e}"));
                self.fail(None, Some(&e), msg.clone());
                Some(msg)
            }
        }
    }
}

impl Plugin for AiCompletion {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        self.refresh();
        let c = Config::load();
        // 启动后自动探一次连接：不在这里直接发请求，免得拖慢第一次补全。
        if c.auto_check && c.enabled && c.backend.usable() && c.backend.key_ready() {
            let _ = host::schedule(PROBE_TIMER, 1200);
        }
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        for event in events {
            match event {
                Event::Timer(id) if id == PROBE_TIMER => {
                    self.probe();
                }
                // 用户动了设置页：菜单里那个临时选择作废，一切以设置页为准。
                Event::Other { kind, .. } if kind == "settings-changed" => {
                    let _ = storage::delete("provider-override");
                    self.balance = None;
                    self.last_notice = None;
                    self.refresh();
                }
                _ => {}
            }
        }
    }

    fn run_command(&mut self, id: &str, _ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let message = match id {
            "toggle" => {
                let off = storage::get("toggle").ok().flatten().as_deref() == Some("off");
                storage::set("toggle", if off { "on" } else { "off" })?;
                self.refresh();
                if Config::load().enabled {
                    "已开启 AI 补全。".to_owned()
                } else {
                    "已关闭 AI 补全。".to_owned()
                }
            }
            "check" => self.probe().unwrap_or_else(|| "检查失败。".into()),
            "select-provider" => {
                let Some(arg) = arg.map(str::trim).filter(|a| !a.is_empty()) else {
                    return Ok(Some("在状态栏图标点开菜单，选一个接口。".into()));
                };
                let b = Backend::of(Kind::from_id(arg));
                if !b.ready() {
                    return Ok(Some(format!("{} 还没配好（Key 或端点），到设置里补上。", b.label)));
                }
                // 记下「选了谁 | 当时设置页的值」：以后设置页一变，这条选择自动作废。
                storage::set(
                    "provider-override",
                    &format!("{}|{}", b.kind.id(), settings_provider()),
                )?;
                self.balance = None;
                self.last_notice = None;
                self.refresh();
                format!("已切换到 {}（{}）。", b.label, b.model)
            }
            "status" => {
                let c = Config::load();
                let b = &c.backend;
                let key = if !b.needs_key() {
                    "不需要".to_owned()
                } else if host::secret_is_set(b.secret) {
                    "已填写".to_owned()
                } else {
                    "未填写".to_owned()
                };
                let balance = self.balance.as_deref().unwrap_or("未知（点「检查连接与余额」）");
                let others: Vec<&str> = Kind::ALL
                    .into_iter()
                    .filter(|k| *k != b.kind)
                    .map(Backend::of)
                    .filter(Backend::ready)
                    .map(|o| o.label)
                    .collect();
                let also = if others.is_empty() {
                    "无其他可用接口".to_owned()
                } else {
                    format!("另有可用接口：{}", others.join("、"))
                };
                // 菜单里只放短原因，完整解释在这里给。
                let why = match self.phase {
                    Some(Phase::Fail | Phase::NoKey) if !self.detail.is_empty() => {
                        format!("｜{}", self.detail)
                    }
                    _ => String::new(),
                };
                format!(
                    "{}｜模型 {}｜端点 {}｜Key {key}｜余额 {balance}｜本次会话补全 {} 次｜{also}{why}",
                    self.status_line(&c),
                    b.model,
                    b.base,
                    self.calls
                )
            }

            "open-settings" => {
                host::open_settings(None)?;
                return Ok(None);
            }
            other => return Err(Error::NotFound(format!("command {other}"))),
        };
        // 状态可能已经变了，之前提示过的失败也许已经解决。
        self.last_notice = None;
        Ok(Some(message))
    }
}

impl Providers for AiCompletion {
    fn inline_completion(&mut self, doc: &Document, at: Position) -> Option<InlineSuggestion> {
        let c = Config::load();
        let b = &c.backend;
        if !c.enabled {
            self.set_phase(Phase::Off, "已关闭");
            return None;
        }
        if !b.usable() {
            self.set_phase(Phase::NoKey, "端点没填");
            self.notice_once("还没填端点：设置 › 插件 › AI 补全 › 自定义端点。".into());
            return None;
        }
        if !b.key_ready() {
            self.set_phase(Phase::NoKey, "没填 Key");
            self.notice_once(format!(
                "还没有填 {} 的 API Key：设置 › 插件 › AI 补全，粘贴 Key 后即可使用。",
                b.label
            ));
            return None;
        }
        // 纯文本、Markdown 里补全多半是噪音。
        if c.skip_plain && matches!(doc.language.as_str(), "plaintext" | "text" | "markdown" | "md" | "log") {
            self.set_phase(Phase::Ready, "就绪 · 当前文件类型跳过补全");
            return None;
        }
        let (url, body) = request_body(doc, at, &c)?;

        self.set_phase(Phase::Working, "正在请求…");

        let mut req = HttpRequest::post(&url, body).header("Content-Type", "application/json");
        if b.needs_key() && host_is_trusted(&b.base, b.kind) {
            req = req.header("Authorization", &format!("Bearer {{{{secret:{}}}}}", b.secret));
        }
        req.timeout_ms = Some(TIMEOUT_MS);

        match host::fetch(&req) {
            Ok(r) if r.status == 200 => match suggestion(&r.text()) {
                Some(insert_text) => {
                    self.calls += 1;
                    self.last_error = None;
                    self.last_notice = None;
                    self.set_phase(Phase::Ok, format!("已连接 · 本次会话补全 {} 次", self.calls));
                    Some(InlineSuggestion { insert_text, replace: None })
                }
                None => {
                    self.set_phase(Phase::Ready, "就绪 · 这次没有可补的内容");
                    None
                }
            },
            // 用户继续输入，请求被取消：正常现象，不报错。
            Err(Error::Cancelled) => {
                self.set_phase(Phase::Ready, "就绪");
                None
            }
            Ok(r) => {
                let text = r.text();
                self.log_once(&format!("HTTP {}: {}", r.status, text.chars().take(300).collect::<String>()));
                let msg = advice(Some(r.status), &text, b.label, &b.model, None);
                self.fail(Some(r.status), None, msg.clone());
                self.notice_once(msg);
                None
            }
            Err(e) => {
                self.log_once(&format!("{e}"));
                let msg = advice(None, "", b.label, &b.model, Some(&e));
                self.fail(None, Some(&e), msg.clone());
                self.notice_once(msg);
                None
            }
        }
    }
}

register_plugin!(AiCompletion, providers);

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document { path: "/p/a.cpp".into(), language: "cpp".into(), version: 1, text: text.into() }
    }

    fn backend(kind: Kind) -> Backend {
        match kind {
            Kind::DeepSeek => Backend {
                kind,
                label: "DeepSeek",
                base: DEEPSEEK_BASE.into(),
                model: DEEPSEEK_MODEL.into(),
                secret: DEEPSEEK_SECRET,
                proto: Proto::Fields,
                send_key: true,
            },
            Kind::Qwen => Backend {
                kind,
                label: "通义千问",
                base: QWEN_BASE.into(),
                model: QWEN_MODEL.into(),
                secret: QWEN_SECRET,
                proto: Proto::FimTokens,
                send_key: true,
            },
            Kind::Custom => Backend {
                kind,
                label: "自定义",
                base: "http://localhost:11434/v1".into(),
                model: "qwen2.5-coder:7b".into(),
                secret: CUSTOM_SECRET,
                proto: Proto::Fields,
                send_key: false,
            },
        }
    }

    fn cfg(kind: Kind) -> Config {
        Config {
            backend: backend(kind),
            max_tokens: DEFAULT_MAX_TOKENS,
            context: DEFAULT_CONTEXT,
            stop_blank: true,
            skip_plain: true,
            auto_check: true,
            enabled: true,
        }
    }

    #[test]
    fn endpoint_is_normalized_without_touching_the_path() {
        assert_eq!(normalize_endpoint("https://api.deepseek.com/beta/"), "https://api.deepseek.com/beta");
        assert_eq!(normalize_endpoint("https://api.deepseek.com/beta/completions"), "https://api.deepseek.com/beta");
        assert_eq!(normalize_endpoint(" http://localhost:8000/v1/ "), "http://localhost:8000/v1");
        // 千问的路径里本来就有 compatible-mode，别被削掉。
        assert_eq!(normalize_endpoint(QWEN_BASE), QWEN_BASE);
    }

    #[test]
    fn the_key_never_leaves_for_a_look_alike_host() {
        assert!(host_is_trusted(DEEPSEEK_BASE, Kind::DeepSeek));
        assert!(host_is_trusted("https://api.deepseek.com:443/beta", Kind::DeepSeek));
        assert!(host_is_trusted(QWEN_BASE, Kind::Qwen));
        assert!(host_is_trusted("https://ws1.cn-beijing.maas.aliyuncs.com/compatible-mode/v1", Kind::Qwen));
        for other in [
            "https://api.deepseek.com@evil.example/beta",
            "https://api.deepseek.com.evil.example",
            "http://api.deepseek.com",
            "https://aliyuncs.com.evil.example",
        ] {
            assert!(!host_is_trusted(other, Kind::DeepSeek), "{other}");
            assert!(!host_is_trusted(other, Kind::Qwen), "{other}");
        }
        // 本地服务走 http，不带 Key，也要能连。
        assert!(host_is_trusted("http://localhost:11434/v1", Kind::Custom));
        assert!(host_is_trusted("http://127.0.0.1:8000/v1", Kind::Custom));
        assert!(!host_is_trusted("http://localhost:11434/v1", Kind::DeepSeek));
        // 明文 HTTP 的外部主机不放行 Key。
        assert!(!host_is_trusted("http://example.com/v1", Kind::Custom));
    }

    #[test]
    fn deepseek_sends_prompt_and_suffix_as_fields() {
        let c = cfg(Kind::DeepSeek);
        let (url, body) = request_body(&doc("int main() {\n    return 0;\n"), Position::new(1, 13), &c).unwrap();
        assert_eq!(url, "https://api.deepseek.com/beta/completions");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["prompt"], "int main() {\n    return 0;");
        assert_eq!(v["suffix"], "\n");
        assert_eq!(v["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(v["stop"][0], "\n\n");
    }

    #[test]
    fn qwen_wraps_the_context_in_fim_tokens() {
        let c = cfg(Kind::Qwen);
        let (url, body) = request_body(&doc("def f(x):\n    return x\n"), Position::new(1, 13), &c).unwrap();
        assert_eq!(url, "https://dashscope.aliyuncs.com/compatible-mode/v1/completions");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["prompt"], "<|fim_prefix|>def f(x):\n    return x<|fim_suffix|>\n<|fim_middle|>");
        assert!(v.get("suffix").is_none(), "qwen has no suffix field");
        // 特殊 token 要进 stop，否则模型会把模板补出来。
        let stop = v["stop"].as_array().unwrap();
        assert!(stop.iter().any(|s| s == "<|fim_middle|>"), "{stop:?}");
    }

    #[test]
    fn custom_backend_uses_its_own_endpoint() {
        let c = cfg(Kind::Custom);
        let (url, body) = request_body(&doc("let x = 1\n"), Position::new(0, 9), &c).unwrap();
        assert_eq!(url, "http://localhost:11434/v1/completions");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["model"], "qwen2.5-coder:7b");
    }

    #[test]
    fn asks_at_the_end_of_a_line_only() {
        let c = cfg(Kind::DeepSeek);
        assert!(request_body(&doc("f(a"), Position::new(0, 3), &c).is_some());
        // 标识符中间：不补。
        assert!(request_body(&doc("let total = sum + 1;"), Position::new(0, 11), &c).is_none());
        // 行中间有代码：不补。
        assert!(request_body(&doc("if (x) return y;"), Position::new(0, 7), &c).is_none());
    }

    #[test]
    fn settings_change_the_request_shape() {
        let mut c = cfg(Kind::DeepSeek);
        c.stop_blank = false;
        c.max_tokens = 32;
        let (_, body) = request_body(&doc("x = 1\n"), Position::new(0, 5), &c).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["max_tokens"], 32);
        assert!(v.get("stop").is_none(), "stop is omitted when the setting is off");
    }

    #[test]
    fn context_is_capped_on_char_boundaries() {
        let long = "中".repeat(DEFAULT_CONTEXT + 50);
        let c = cfg(Kind::DeepSeek);
        let (_, body) =
            request_body(&doc(&format!("{long}\n")), Position::new(0, (DEFAULT_CONTEXT + 50) as u32), &c).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        let prompt = v["prompt"].as_str().unwrap();
        assert_eq!(prompt.chars().count(), DEFAULT_CONTEXT);
        assert!(prompt.chars().all(|ch| ch == '中'), "did not split a character");
    }

    #[test]
    fn parses_and_cleans_the_completion() {
        assert_eq!(suggestion(r#"{"choices":[{"text":"a + b\n"}]}"#).unwrap(), "a + b");
        assert_eq!(suggestion(r#"{"choices":[{"text":"```cpp\nreturn 0;\n```"}]}"#).unwrap(), "return 0;");
        assert_eq!(suggestion(r#"{"choices":[{"text":"   "}]}"#), None, "blank");
        assert_eq!(suggestion(r#"{"error":{"message":"nope"}}"#), None, "no choices");
        assert_eq!(suggestion("not json"), None);
        // 千问把模板尾巴吐出来了，截断掉。
        assert_eq!(suggestion(r#"{"choices":[{"text":"return x<|fim_pad|>garbage"}]}"#).unwrap(), "return x");
    }

    #[test]
    fn balance_is_only_for_deepseek() {
        assert_eq!(
            parse_balance(r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"42.00"}]}"#)
                .as_deref(),
            Some("CNY 42.00")
        );
        assert_eq!(parse_balance(r#"{"object":"list","data":[]}"#), None);
    }

    #[test]
    fn probe_uses_the_right_endpoint_per_backend() {
        assert_eq!(backend(Kind::DeepSeek).probe_request().1, "https://api.deepseek.com/user/balance");
        let (method, url, body) = backend(Kind::Qwen).probe_request();
        assert_eq!(
            (method.as_str(), url.as_str()),
            ("POST", "https://dashscope.aliyuncs.com/compatible-mode/v1/completions")
        );
        assert!(body.unwrap().contains("<|fim_prefix|>"));
        let (method, url, _) = backend(Kind::Custom).probe_request();
        assert_eq!((method.as_str(), url.as_str()), ("GET", "http://localhost:11434/v1/models"));
    }

    #[test]
    fn failures_say_why_and_what_to_do() {
        assert!(advice(Some(401), "", "通义千问", "m", None).contains("API Key"));
        assert!(advice(Some(402), "", "DeepSeek", "m", None).contains("余额"));
        assert!(advice(Some(404), "", "自定义", "m", None).contains("端点"));
        assert!(advice(Some(429), "", "e", "m", None).contains("限流"));
        assert!(advice(Some(503), "", "DeepSeek", "m", None).contains("繁忙"));
        let denied = advice(None, "", "e", "m", Some(&Error::Denied("net:api.deepseek.com".into())));
        assert!(denied.contains("设置 › 插件"), "{denied}");
        let timeout = advice(None, "", "e", "m", Some(&Error::Failed("operation timed out".into())));
        assert!(timeout.contains("超时"), "{timeout}");
        // 被取消不提示。
        assert!(advice(None, "", "e", "m", Some(&Error::Cancelled)).is_empty());
    }

    #[test]
    fn a_menu_pick_expires_when_the_settings_page_changes() {
        assert_eq!(pick_override(Some("qwen|deepseek"), "deepseek"), Some(Kind::Qwen));
        assert_eq!(pick_override(Some("custom|"), ""), Some(Kind::Custom));
        // 设置页后来改过：菜单里那次选择作废，以设置页为准。
        assert_eq!(pick_override(Some("qwen|deepseek"), "custom"), None);
        assert_eq!(pick_override(Some("garbage"), "deepseek"), None);
        assert_eq!(pick_override(Some("|"), ""), Some(Kind::DeepSeek));
        assert_eq!(pick_override(Some("|"), "deepseek"), None, "快照对不上就不算数");
        assert_eq!(pick_override(None, "deepseek"), None);
    }

    #[test]
    fn every_kind_has_a_stable_id() {
        for kind in Kind::ALL {
            assert_eq!(Kind::from_id(kind.id()), kind);
        }
        assert_eq!(Kind::from_id("nonsense"), Kind::DeepSeek);
    }

    #[test]
    fn failures_are_labelled_short_enough_for_the_menu() {
        assert_eq!(reason_of(Some(401), None), "Key 无效");
        assert_eq!(reason_of(Some(422), None), "模型不支持补全");
        assert_eq!(reason_of(Some(503), None), "服务商忙");
        assert_eq!(reason_of(Some(418), None), "请求失败");
        assert_eq!(reason_of(None, Some(&Error::Denied("net:x.example".into()))), "没有网络权限");
        assert_eq!(reason_of(None, Some(&Error::Failed("operation timed out".into()))), "响应超时");
        for code in [400u16, 401, 402, 403, 404, 422, 429, 500] {
            assert!(reason_of(Some(code), None).chars().count() <= 8, "{code}");
        }
    }

    #[test]
    fn menu_headers_stay_on_one_line() {
        assert_eq!(cap("就绪 · DeepSeek / deepseek-chat", 48), "就绪 · DeepSeek / deepseek-chat");
        // 换行和多余空白压掉。
        assert_eq!(cap("没有网络权限\n（net:x）  ：到设置", 48), "没有网络权限 （net:x） ：到设置");
        // 太长就截到 max（含那个省略号）。
        let long = cap(&"超".repeat(100), 10);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
        // 中文按字符算，不劈开。
        assert_eq!(cap("中文中文中文", 5), "中文中文…");
    }

    #[test]
    fn a_long_suggestion_is_cut() {
        assert_eq!(clean("x = 1"), "x = 1");
        assert_eq!(clean(&"a".repeat(MAX_INSERT_CHARS + 100)).chars().count(), MAX_INSERT_CHARS);
    }
}

//! DeepSeek 内联补全插件（OpenIDEA）
//!
//! 用 DeepSeek 的 FIM（fill-in-the-middle）接口 `/beta/completions` 在光标处
//! 生成幽灵文本：`prompt` 是光标前的内容，`suffix` 是光标后的内容，模型直接
//! 续写中间那一段，不需要任何提示词工程。
//!
//! 状态栏那一项同时是仪表盘和控制面板：
//! - 平时只显示图标，补全进行中是「…」，刚成功是「✓」，失败是「✕」，关闭是「off」；
//! - 点开是菜单：开关、检查连接与余额、看详情、打开设置；
//! - tooltip 里写着当前模型、连接情况和失败原因。
//!
//! 其他要点：
//! - 只在「值得补」的位置发请求（行尾、或光标后只剩闭合符号），避免在标识符
//!   中间乱猜。
//! - API Key 由 IDE 存钥匙串，插件只写 `{{secret:api-key}}` 占位符，代码里
//!   永远看不到明文；并且只在 endpoint 确实是 api.deepseek.com 时才带 key。
//! - 用户继续输入时 IDE 会取消请求（`Error::Cancelled`），这种情况静默处理。

use openidea_plugin::host::{self, storage};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::text::offset;
use openidea_plugin::{
    Context, Error, Event, HttpRequest, Invocation, LogLevel, NotificationLevel, Plugin, Position,
    StatusItem, StatusMenuEntry, register_plugin,
};
use serde_json::{Value, json};

/// DeepSeek 的 FIM 端点（正式接口在 `/beta` 下）。
const DEFAULT_ENDPOINT: &str = "https://api.deepseek.com/beta";
const DEFAULT_MODEL: &str = "deepseek-chat";
const SECRET: &str = "api-key";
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

/// 状态栏的六种表情。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// 关掉了。
    Off,
    /// 还没填 API Key。
    NoKey,
    /// 就绪，等着下一次输入。
    Ready,
    /// 正在等 DeepSeek 回话。
    Working,
    /// 最近一次请求成功（或连接检查成功）。
    Ok,
    /// 最近一次失败，`detail` 里是原因。
    Fail,
}

#[derive(Default)]
pub struct DeepSeekCompletion {
    /// 当前状态；`None` 表示还没渲染过。
    phase: Option<Phase>,
    /// 状态栏 tooltip / 菜单里的细节：失败原因、补全次数等。
    detail: String,
    /// 最近一次查到的余额，例如 `CNY 42.00`。
    balance: Option<String>,
    /// 本次会话补全成功的次数。
    calls: u32,
    /// 上一次失败的原因，避免每个键都写一行日志。
    last_error: Option<String>,
    /// 上一次给用户看的提示，避免反复弹气泡。
    last_notice: Option<String>,
}

/// 运行期配置，全部来自设置页（`settings.schema.json`）。
pub(crate) struct Config {
    endpoint: String,
    model: String,
    max_tokens: u32,
    context: usize,
    stop_blank: bool,
    skip_plain: bool,
    auto_check: bool,
    enabled: bool,
}

impl Config {
    fn load() -> Self {
        let s = |key: &str, default: &str| {
            host::setting_string(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| default.to_owned())
        };
        let n = |key: &str, default: f64| host::setting_number(key).unwrap_or(default);
        let b = |key: &str, default: bool| host::setting_bool(key).unwrap_or(default);

        // 设置页的开关关掉，或者状态栏菜单临时关掉，都算关。
        let toggled_off = storage::get("toggle").ok().flatten().as_deref() == Some("off");
        Self {
            endpoint: normalize_endpoint(&s("endpoint", DEFAULT_ENDPOINT)),
            model: s("model", DEFAULT_MODEL),
            max_tokens: n("maxTokens", DEFAULT_MAX_TOKENS as f64).clamp(16.0, 512.0) as u32,
            context: n("contextChars", DEFAULT_CONTEXT as f64).clamp(500.0, 8000.0) as usize,
            stop_blank: b("stopAtBlankLine", true),
            skip_plain: b("skipPlainText", true),
            auto_check: b("autoCheck", true),
            enabled: b("enabled", true) && !toggled_off,
        }
    }
}

/// 把用户填的各种写法收拾成 FIM 端点：
/// `https://api.deepseek.com` → `https://api.deepseek.com/beta`。
pub fn normalize_endpoint(raw: &str) -> String {
    let url = raw.trim().trim_end_matches('/');
    let url = url.strip_suffix("/completions").unwrap_or(url);
    let url = url.trim_end_matches('/');
    // DeepSeek 的 FIM 只在 /beta 下；用户填了裸域名或 /v1 就自动纠正。
    if url == "https://api.deepseek.com" || url == "https://api.deepseek.com/v1" {
        return "https://api.deepseek.com/beta".to_owned();
    }
    url.to_owned()
}

/// 只有确实连 api.deepseek.com 时才允许带 key，避免被相似域名骗走。
pub fn is_deepseek(endpoint: &str) -> bool {
    let Some(rest) = endpoint.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    matches!(authority, "api.deepseek.com" | "api.deepseek.com:443")
}

/// 查余额的地址：DeepSeek 用 `/user/balance`，别家后端退化成 `/models`。
pub fn probe_url(endpoint: &str) -> String {
    if is_deepseek(endpoint) {
        return "https://api.deepseek.com/user/balance".into();
    }
    let base = endpoint.trim_end_matches('/');
    let base = base.strip_suffix("/beta").unwrap_or(base);
    format!("{base}/models")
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
    if out.chars().count() > MAX_INSERT_CHARS {
        out = out.chars().take(MAX_INSERT_CHARS).collect();
    }
    out
}

/// 组装 `/beta/completions` 的请求体；不在可补全位置时返回 `None`。
pub(crate) fn request_body(doc: &Document, at: Position, c: &Config) -> Option<String> {
    let at = offset(&doc.text, at)?;
    let (before, after) = doc.text.split_at(at);

    // 光标后这一行还有实际代码，说明在行中间，不猜。
    let rest_of_line = after.split('\n').next().unwrap_or("");
    if !rest_of_line.chars().all(|ch| TRAILING_OK.contains(ch)) {
        return None;
    }

    let mut body = json!({
        "model": c.model,
        "prompt": tail(before, c.context),
        "suffix": head(after, (c.context / 3).max(200)),
        "max_tokens": c.max_tokens,
        "temperature": 0,
    });
    if c.stop_blank {
        body["stop"] = json!(["\n\n"]);
    }
    Some(body.to_string())
}

/// 从 FIM 响应里取出 `choices[0].text`。
pub fn suggestion(response: &str) -> Option<String> {
    let v: Value = serde_json::from_str(response).ok()?;
    let text = v.get("choices")?.get(0)?.get("text")?.as_str()?;
    let cleaned = clean(text);
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// 请求失败时告诉用户「为什么 + 怎么办」。
pub fn advice(status: Option<u16>, body: &str, endpoint: &str, model: &str, err: Option<&Error>) -> String {
    if let Some(e) = err {
        return match e {
            Error::Denied(cap) => format!(
                "没有网络权限（{cap}）：打开 设置 › 插件 › DeepSeek 补全 › 查看权限，允许访问 {endpoint}。"
            ),
            Error::Cancelled => String::new(),
            Error::Failed(m) if m.contains("timed out") => format!("{endpoint} 响应超时，稍后再试。"),
            Error::Failed(m) => format!("无法连接 {endpoint}：{m}"),
            other => format!("请求失败：{other}"),
        };
    }
    let detail = body.chars().take(180).collect::<String>();
    match status {
        Some(401) => "API Key 无效。到 设置 › 插件 › DeepSeek 补全 重新填 sk- 开头的 Key。".into(),
        Some(402) => "DeepSeek 账户余额不足，充值后再试。".into(),
        Some(422) => format!("请求被拒绝（模型 {model} 可能不支持 FIM 补全）：{detail}"),
        Some(429) => "请求太频繁被限流，停一下再输入。".into(),
        Some(500 | 502 | 503) => "DeepSeek 服务器繁忙，稍后再试。".into(),
        Some(code) => format!("HTTP {code}：{detail}"),
        None => detail,
    }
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
    StatusMenuEntry::Action {
        label: label.into(),
        description: None,
        command: command.into(),
        argument: None,
    }
}

impl DeepSeekCompletion {
    /// 状态栏上那个表情。
    fn face(&self) -> (&'static str, String) {
        let c = Config::load();
        match self.phase.unwrap_or(Phase::Ready) {
            Phase::Off => ("off", "DeepSeek 补全已关闭".into()),
            Phase::NoKey => ("!", "还没填 DeepSeek API Key".into()),
            Phase::Ready => ("", format!("DeepSeek 补全就绪 · {}", c.model)),
            Phase::Working => ("…", "正在向 DeepSeek 请求补全".into()),
            Phase::Ok => ("✓", self.status_line(&c)),
            Phase::Fail => ("✕", format!("未连接 · {}", self.detail)),
        }
    }

    fn status_line(&self, c: &Config) -> String {
        match self.phase.unwrap_or(Phase::Ready) {
            Phase::Off => "状态：已关闭".into(),
            Phase::NoKey => "状态：未填 API Key".into(),
            Phase::Ready => format!("就绪 · {}", c.model),
            Phase::Working => "状态：正在请求…".into(),
            Phase::Ok => match &self.balance {
                Some(b) => format!("已连接 · 余额 {b}"),
                None => "已连接 DeepSeek".into(),
            },
            Phase::Fail => format!("未连接 · {}", self.detail),
        }
    }

    fn menu(&self, c: &Config) -> Vec<StatusMenuEntry> {
        vec![
            StatusMenuEntry::Header(format!("DeepSeek 补全 · {}", c.model)),
            StatusMenuEntry::Header(self.status_line(c)),
            StatusMenuEntry::Separator,
            action(if c.enabled { "关闭补全" } else { "开启补全" }, "toggle"),
            action("检查连接与余额", "check"),
            action("查看状态详情", "status"),
            StatusMenuEntry::Separator,
            action("打开设置…", "open-settings"),
        ]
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

    fn notice_once(&mut self, message: String) {
        if message.is_empty() || self.last_notice.as_ref() == Some(&message) {
            return;
        }
        host::notify(NotificationLevel::Warning, "DeepSeek 补全", &message);
        self.last_notice = Some(message);
    }

    fn log_once(&mut self, message: &str) {
        if self.last_error.as_deref() != Some(message) {
            host::log(LogLevel::Warn, message);
            self.last_error = Some(message.to_owned());
        }
    }

    /// 查一次连接（顺带拿余额），返回给用户看的一句话。
    fn probe(&mut self) -> Option<String> {
        let c = Config::load();
        if !host::secret_is_set(SECRET) {
            self.balance = None;
            self.set_phase(Phase::NoKey, "未填 API Key");
            return Some("还没填 API Key：设置 › 插件 › DeepSeek 补全 › API Key。".into());
        }
        if !c.enabled {
            self.set_phase(Phase::Off, "已关闭");
            return Some("补全当前是关闭状态。".into());
        }

        let url = probe_url(&c.endpoint);
        // 网络探测可能超过命令的 5 秒预算，开个任务续命。
        let _task = host::begin_task("检查 DeepSeek 连接", false);
        let mut req = HttpRequest::get(&url);
        if is_deepseek(&c.endpoint) {
            req = req.header("Authorization", "Bearer {{secret:api-key}}");
        }
        req.timeout_ms = Some(6000);

        match host::fetch(&req) {
            Ok(r) if r.status == 200 => {
                self.balance = parse_balance(&r.text());
                self.last_error = None;
                let line = match &self.balance {
                    Some(b) => format!("已连接 DeepSeek，余额 {b}"),
                    None => "已连接 DeepSeek。".into(),
                };
                self.set_phase(Phase::Ok, line.clone());
                Some(line)
            }
            Ok(r) => {
                let text = r.text();
                let msg = advice(Some(r.status), &text, &c.endpoint, &c.model, None);
                self.log_once(&format!(
                    "probe HTTP {}: {}",
                    r.status,
                    text.chars().take(200).collect::<String>()
                ));
                self.set_phase(Phase::Fail, msg.clone());
                Some(msg)
            }
            Err(e) => {
                let msg = advice(None, "", &c.endpoint, &c.model, Some(&e));
                self.log_once(&format!("probe: {e}"));
                self.set_phase(Phase::Fail, msg.clone());
                Some(msg)
            }
        }
    }
}

impl Plugin for DeepSeekCompletion {
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        let c = Config::load();
        let phase = if !c.enabled {
            Phase::Off
        } else if !host::secret_is_set(SECRET) {
            Phase::NoKey
        } else {
            Phase::Ready
        };
        self.phase = Some(phase);
        self.detail = String::new();
        self.render();

        // 启动后自动探一次连接：不在这里直接发请求，免得拖慢第一次补全。
        if c.auto_check && c.enabled && host::secret_is_set(SECRET) {
            let _ = host::schedule(PROBE_TIMER, 1200);
        }
        Ok(())
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        for event in events {
            if let Event::Timer(id) = event {
                if id == PROBE_TIMER {
                    self.probe();
                }
            }
        }
    }

    fn run_command(&mut self, id: &str, _ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let _ = arg;
        let message = match id {
            "toggle" => {
                let off = storage::get("toggle").ok().flatten().as_deref() == Some("off");
                storage::set("toggle", if off { "on" } else { "off" })?;
                let enabled = Config::load().enabled;
                if enabled {
                    self.set_phase(Phase::Ready, "就绪");
                    "已开启 DeepSeek 补全。".to_owned()
                } else {
                    self.set_phase(Phase::Off, "已关闭");
                    "已关闭 DeepSeek 补全。".to_owned()
                }
            }
            "check" => self.probe().unwrap_or_else(|| "检查失败。".into()),
            "status" => {
                let c = Config::load();
                let key = if host::secret_is_set(SECRET) { "已填写" } else { "未填写" };
                let balance = self.balance.as_deref().unwrap_or("未知（点「检查连接与余额」）");
                format!(
                    "{}｜模型 {}｜端点 {}｜Key {key}｜余额 {balance}｜本次会话补全 {} 次",
                    self.status_line(&c),
                    c.model,
                    c.endpoint,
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

impl Providers for DeepSeekCompletion {
    fn inline_completion(&mut self, doc: &Document, at: Position) -> Option<InlineSuggestion> {
        let c = Config::load();
        if !c.enabled {
            self.set_phase(Phase::Off, "已关闭");
            return None;
        }
        if !host::secret_is_set(SECRET) {
            self.set_phase(Phase::NoKey, "未填 API Key");
            self.notice_once(
                "还没有填 DeepSeek API Key：设置 › 插件 › DeepSeek 补全 › API Key，粘贴 sk- 开头的 Key。"
                    .into(),
            );
            return None;
        }
        // 纯文本、Markdown 里补全多半是噪音。
        if c.skip_plain && matches!(doc.language.as_str(), "plaintext" | "text" | "markdown" | "md" | "log") {
            self.set_phase(Phase::Ready, "就绪 · 当前文件类型跳过补全");
            return None;
        }
        let body = request_body(doc, at, &c)?;

        self.set_phase(Phase::Working, "正在请求…");

        let mut req = HttpRequest::post(&format!("{}/completions", c.endpoint.trim_end_matches('/')), body)
            .header("Content-Type", "application/json");
        if is_deepseek(&c.endpoint) {
            req = req.header("Authorization", "Bearer {{secret:api-key}}");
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
                let msg = advice(Some(r.status), &text, &c.endpoint, &c.model, None);
                self.set_phase(Phase::Fail, msg.clone());
                self.notice_once(msg);
                None
            }
            Err(e) => {
                self.log_once(&format!("{e}"));
                let msg = advice(None, "", &c.endpoint, &c.model, Some(&e));
                self.set_phase(Phase::Fail, msg.clone());
                self.notice_once(msg);
                None
            }
        }
    }
}

register_plugin!(DeepSeekCompletion, providers);

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document { path: "/p/a.cpp".into(), language: "cpp".into(), version: 1, text: text.into() }
    }

    fn cfg() -> Config {
        Config {
            endpoint: DEFAULT_ENDPOINT.into(),
            model: DEFAULT_MODEL.into(),
            max_tokens: DEFAULT_MAX_TOKENS,
            context: DEFAULT_CONTEXT,
            stop_blank: true,
            skip_plain: true,
            auto_check: true,
            enabled: true,
        }
    }

    #[test]
    fn endpoint_is_normalized_to_the_beta_fim_path() {
        for input in [
            "https://api.deepseek.com",
            "https://api.deepseek.com/",
            "https://api.deepseek.com/v1",
            "https://api.deepseek.com/beta",
            "https://api.deepseek.com/beta/",
            " https://api.deepseek.com/beta/completions ",
        ] {
            assert_eq!(normalize_endpoint(input), "https://api.deepseek.com/beta", "{input}");
        }
        // 别的后端原样保留，只去掉尾斜杠和 /completions。
        assert_eq!(normalize_endpoint("http://localhost:8000/v1/"), "http://localhost:8000/v1");
        assert_eq!(normalize_endpoint("http://localhost:8000/v1/completions"), "http://localhost:8000/v1");
    }

    #[test]
    fn the_key_never_leaves_for_a_look_alike_host() {
        assert!(is_deepseek("https://api.deepseek.com/beta"));
        assert!(is_deepseek("https://api.deepseek.com:443"));
        for other in [
            "https://api.deepseek.com@evil.example/beta",
            "https://api.deepseek.com.evil.example",
            "http://api.deepseek.com",
            "https://api.deepseek.com.cn",
            "https://localhost:8000/v1",
        ] {
            assert!(!is_deepseek(other), "{other}");
        }
    }

    #[test]
    fn the_probe_goes_to_the_balance_endpoint_only_for_deepseek() {
        assert_eq!(probe_url("https://api.deepseek.com/beta"), "https://api.deepseek.com/user/balance");
        assert_eq!(probe_url("http://localhost:8000/v1"), "http://localhost:8000/v1/models");
        assert_eq!(
            parse_balance(r#"{"is_available":true,"balance_infos":[{"currency":"CNY","total_balance":"42.00"}]}"#)
                .as_deref(),
            Some("CNY 42.00")
        );
        assert_eq!(parse_balance(r#"{"error":"nope"}"#), None);
    }

    #[test]
    fn asks_at_the_end_of_a_line_only() {
        let body = request_body(&doc("int main() {\n    return 0;\n"), Position::new(1, 13), &cfg()).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["model"], DEFAULT_MODEL);
        assert_eq!(v["prompt"], "int main() {\n    return 0;");
        assert_eq!(v["suffix"], "\n");
        assert_eq!(v["max_tokens"], DEFAULT_MAX_TOKENS);
        assert_eq!(v["stop"][0], "\n\n");

        // 光标后只剩闭合符号：可以补。
        assert!(request_body(&doc("f(a"), Position::new(0, 3), &cfg()).is_some());
        // 标识符中间：不补。
        assert!(request_body(&doc("let total = sum + 1;"), Position::new(0, 11), &cfg()).is_none());
        // 行中间有代码：不补。
        assert!(request_body(&doc("if (x) return y;"), Position::new(0, 7), &cfg()).is_none());
    }

    #[test]
    fn settings_change_the_request_shape() {
        let mut c = cfg();
        c.stop_blank = false;
        c.max_tokens = 32;
        let body = request_body(&doc("x = 1\n"), Position::new(0, 5), &c).unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["max_tokens"], 32);
        assert!(v.get("stop").is_none(), "stop is omitted when the setting is off");
    }

    #[test]
    fn context_is_capped_on_char_boundaries() {
        let long = "中".repeat(DEFAULT_CONTEXT + 50);
        let body = request_body(&doc(&format!("{long}\n")), Position::new(0, (DEFAULT_CONTEXT + 50) as u32), &cfg())
            .unwrap();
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
    }

    #[test]
    fn failures_say_why_and_what_to_do() {
        assert!(advice(Some(401), "", "e", "m", None).contains("API Key"));
        assert!(advice(Some(402), "", "e", "m", None).contains("余额"));
        assert!(advice(Some(429), "", "e", "m", None).contains("限流"));
        assert!(advice(Some(503), "", "e", "m", None).contains("繁忙"));
        let denied = advice(
            None,
            "",
            "https://api.deepseek.com/beta",
            "m",
            Some(&Error::Denied("net:api.deepseek.com".into())),
        );
        assert!(denied.contains("设置 › 插件"), "{denied}");
        let timeout = advice(None, "", "e", "m", Some(&Error::Failed("operation timed out".into())));
        assert!(timeout.contains("超时"), "{timeout}");
        // 被取消不提示。
        assert!(advice(None, "", "e", "m", Some(&Error::Cancelled)).is_empty());
    }

    #[test]
    fn a_long_suggestion_is_cut() {
        assert_eq!(clean("x = 1"), "x = 1");
        assert_eq!(clean(&"a".repeat(MAX_INSERT_CHARS + 100)).chars().count(), MAX_INSERT_CHARS);
    }
}

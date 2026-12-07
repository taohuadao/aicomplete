//! DeepSeek 内联补全插件（OpenIDEA）
//!
//! 用 DeepSeek 的 FIM（fill-in-the-middle）接口 `/beta/completions` 在光标处
//! 生成幽灵文本：`prompt` 是光标前的内容，`suffix` 是光标后的内容，模型直接
//! 续写中间那一段，不需要任何提示词工程。
//!
//! 几个设计要点：
//! - 只在“值得补”的位置发请求（行尾、或光标后只剩闭合符号），避免在标识符
//!   中间乱猜。
//! - API Key 由 IDE 存钥匙串，插件只写 `{{secret:api-key}}` 占位符，代码里
//!   永远看不到明文；并且只在 endpoint 确实是 api.deepseek.com 时才带 key。
//! - 用户继续输入时 IDE 会取消请求（`Error::Cancelled`），这种情况静默处理，
//!   不当作错误。

use openidea_plugin::host::{self, storage};
use openidea_plugin::providers::{Document, InlineSuggestion, Providers};
use openidea_plugin::text::offset;
use openidea_plugin::{
    Error, HttpRequest, Invocation, LogLevel, NotificationLevel, Plugin, Position, register_plugin,
};
use serde_json::{Value, json};

/// DeepSeek 的 FIM 端点（正式接口在 `/beta` 下）。
const DEFAULT_ENDPOINT: &str = "https://api.deepseek.com/beta";
const DEFAULT_MODEL: &str = "deepseek-chat";
const SECRET: &str = "api-key";

/// 送给模型的光标前后上下文（字符数，约 1–1.5K tokens）。
const PREFIX_CHARS: usize = 4000;
const SUFFIX_CHARS: usize = 1500;
/// 单次最多生成的 token 数。
const MAX_TOKENS: u32 = 128;
/// 单条补全的字符上限，防模型跑飞。
const MAX_INSERT_CHARS: usize = 600;
const TIMEOUT_MS: u32 = 8000;

/// 光标后仍是这些字符时才算“行尾”，可以补全。
const TRAILING_OK: &str = ")]}>;,'\"` \t";

#[derive(Default)]
pub struct DeepSeekCompletion {
    /// 上一次失败的原因，避免每个键都写一行日志。
    last_error: Option<String>,
    /// 上一次给用户看的提示，避免反复弹气泡。
    last_notice: Option<String>,
}

struct Config {
    endpoint: String,
    model: String,
    enabled: bool,
}

fn config() -> Config {
    let get = |key: &str| storage::get(key).ok().flatten();
    Config {
        endpoint: normalize_endpoint(&get("endpoint").unwrap_or_else(|| DEFAULT_ENDPOINT.into())),
        model: get("model").unwrap_or_else(|| DEFAULT_MODEL.into()),
        enabled: get("enabled").as_deref() != Some("false"),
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

/// 模型返回的文本要不要？顺手清掉模型爱加的东西。
pub fn clean(text: &str) -> String {
    let mut out = text.trim_end().to_owned();

    // ```cpp ... ``` 围栏
    if let Some(rest) = out.strip_prefix("```") {
        let body = rest.split_once('\n').map_or("", |(_, b)| b);
        out = body.trim_end().trim_end_matches("```").trim_end().to_owned();
    }
    // 首行是上一行的重复（模型偶尔会把上下文再吐一遍）
    if let Some((first, rest)) = out.split_once('\n')
        && rest.trim().is_empty()
        && first.trim().is_empty()
    {
        out = rest.trim_start_matches('\n').to_owned();
    }
    if out.chars().count() > MAX_INSERT_CHARS {
        out = out.chars().take(MAX_INSERT_CHARS).collect();
    }
    out
}

/// 组装 `/beta/completions` 的请求体；不在可补全位置时返回 `None`。
pub fn request_body(doc: &Document, at: Position, model: &str) -> Option<String> {
    let at = offset(&doc.text, at)?;
    let (before, after) = doc.text.split_at(at);

    // 光标后这一行还有实际代码，说明在行中间，不猜。
    let rest_of_line = after.split('\n').next().unwrap_or("");
    if !rest_of_line.chars().all(|c| TRAILING_OK.contains(c)) {
        return None;
    }

    let body = json!({
        "model": model,
        "prompt": tail(before, PREFIX_CHARS),
        "suffix": head(after, SUFFIX_CHARS),
        "max_tokens": MAX_TOKENS,
        "temperature": 0,
        "stop": ["\n\n"],
    });
    Some(body.to_string())
}

/// 从 FIM 响应里取出 `choices[0].text`。
pub fn suggestion(response: &str) -> Option<String> {
    let v: Value = serde_json::from_str(response).ok()?;
    let text = v.get("choices")?.get(0)?.get("text")?.as_str()?;
    let cleaned = clean(text);
    (!cleaned.trim().is_empty()).then_some(cleaned)
}

/// 请求失败时告诉用户“为什么 + 怎么办”，同一个原因只提示一次。
pub fn advice(status: Option<u16>, body: &str, endpoint: &str, model: &str, err: Option<&Error>) -> String {
    if let Some(e) = err {
        return match e {
            Error::Denied(cap) => format!(
                "没有网络权限（{cap}）：打开 设置 › 插件 › DeepSeek 补全 › 查看权限，允许访问 {endpoint}。"
            ),
            Error::Cancelled => String::new(),
            Error::Failed(m) if m.contains("timed out") => {
                format!("{endpoint} 响应超时，稍后再试，或换成更小的模型。")
            }
            Error::Failed(m) => format!("无法连接 {endpoint}：{m}"),
            other => format!("请求失败：{other}"),
        };
    }
    let detail = body.chars().take(180).collect::<String>();
    match status {
        Some(401) => "API Key 无效。到 设置 › 插件 › DeepSeek 补全 重新填写 sk- 开头的 Key。".into(),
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

impl DeepSeekCompletion {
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
}

impl Providers for DeepSeekCompletion {
    fn inline_completion(&mut self, doc: &Document, at: Position) -> Option<InlineSuggestion> {
        let c = config();
        if !c.enabled {
            return None;
        }
        if !host::secret_is_set(SECRET) {
            self.notice_once(
                "还没有填 DeepSeek API Key：设置 › 插件 › DeepSeek 补全 › API Key，粘贴 sk- 开头的 Key。"
                    .into(),
            );
            return None;
        }
        let body = request_body(doc, at, &c.model)?;

        let mut req = HttpRequest::post(
            &format!("{}/completions", c.endpoint.trim_end_matches('/')),
            body,
        )
        .header("Content-Type", "application/json");
        if is_deepseek(&c.endpoint) {
            req = req.header("Authorization", "Bearer {{secret:api-key}}");
        }
        req.timeout_ms = Some(TIMEOUT_MS);

        match host::fetch(&req) {
            Ok(r) if r.status == 200 => {
                self.last_error = None;
                self.last_notice = None;
                suggestion(&r.text()).map(|insert_text| InlineSuggestion { insert_text, replace: None })
            }
            // 用户继续输入，请求被取消：正常现象。
            Err(Error::Cancelled) => None,
            Ok(r) => {
                let text = r.text();
                self.log_once(&format!("HTTP {}: {}", r.status, text.chars().take(300).collect::<String>()));
                let msg = advice(Some(r.status), &text, &c.endpoint, &c.model, None);
                self.notice_once(msg);
                None
            }
            Err(e) => {
                self.log_once(&format!("{e}"));
                let msg = advice(None, "", &c.endpoint, &c.model, Some(&e));
                self.notice_once(msg);
                None
            }
        }
    }
}

impl Plugin for DeepSeekCompletion {
    fn run_command(&mut self, id: &str, _ctx: &Invocation, arg: Option<&str>) -> Result<Option<String>, Error> {
        let message = match id {
            "toggle" => {
                let enabled = !config().enabled;
                storage::set("enabled", if enabled { "true" } else { "false" })?;
                if enabled { "已开启 DeepSeek 补全。" } else { "已关闭 DeepSeek 补全。" }.to_owned()
            }
            "set-model" => {
                let current = config().model;
                let Some(model) = ask(arg, "DeepSeek 模型（deepseek-chat / deepseek-reasoner）", &current)? else {
                    return Ok(None);
                };
                storage::set("model", &model)?;
                format!("补全模型已设为 {model}。")
            }
            "set-endpoint" => {
                let current = config().endpoint;
                let Some(url) = ask(arg, "FIM 端点 URL", &current)? else {
                    return Ok(None);
                };
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("请填完整 URL，例如 https://api.deepseek.com/beta".into());
                }
                let url = normalize_endpoint(&url);
                storage::set("endpoint", &url)?;
                format!("补全端点已设为 {url}。")
            }
            "status" => {
                let c = config();
                let key = if host::secret_is_set(SECRET) { "已填写" } else { "未填写" };
                format!(
                    "开关：{}｜模型：{}｜端点：{}｜API Key：{key}",
                    if c.enabled { "开" } else { "关" },
                    c.model,
                    c.endpoint
                )
            }
            "reset" => {
                storage::delete("endpoint")?;
                storage::delete("model")?;
                storage::set("enabled", "true")?;
                format!("已恢复默认：{DEFAULT_MODEL} @ {DEFAULT_ENDPOINT}。")
            }
            other => return Err(Error::NotFound(format!("command {other}"))),
        };
        // 设置变了，之前提示过的失败可能已经解决，允许再提示一次。
        self.last_notice = None;
        host::notify(NotificationLevel::Info, "DeepSeek 补全", &message);
        Ok(Some(message))
    }
}

/// 命令参数，没有参数时弹输入框（预填当前值）；取消返回 `None`。
fn ask(arg: Option<&str>, prompt: &str, current: &str) -> Result<Option<String>, Error> {
    let value = match arg {
        Some(a) => Some(a.to_owned()),
        None => host::input(prompt, Some(current))?,
    };
    Ok(value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty()))
}

register_plugin!(DeepSeekCompletion, providers);

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str) -> Document {
        Document { path: "/p/a.cpp".into(), language: "cpp".into(), version: 1, text: text.into() }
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
    fn asks_at_the_end_of_a_line_only() {
        let body = request_body(&doc("int main() {\n    return 0;\n"), Position::new(1, 13), "deepseek-chat").unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["model"], "deepseek-chat");
        assert_eq!(v["prompt"], "int main() {\n    return 0;");
        assert_eq!(v["suffix"], "\n");
        assert_eq!(v["max_tokens"], MAX_TOKENS);

        // 光标后只剩闭合符号：可以补。
        assert!(request_body(&doc("f(a"), Position::new(0, 3), "m").is_some());
        // 标识符中间：不补。
        assert!(request_body(&doc("let total = sum + 1;"), Position::new(0, 11), "m").is_none());
        // 行中间有代码：不补。
        assert!(request_body(&doc("if (x) return y;"), Position::new(0, 7), "m").is_none());
    }

    #[test]
    fn context_is_capped_on_char_boundaries() {
        let long = "中".repeat(PREFIX_CHARS + 50);
        let body = request_body(&doc(&format!("{long}\n")), Position::new(0, (PREFIX_CHARS + 50) as u32), "m").unwrap();
        let v: Value = serde_json::from_str(&body).unwrap();
        let prompt = v["prompt"].as_str().unwrap();
        assert_eq!(prompt.chars().count(), PREFIX_CHARS);
        assert!(prompt.chars().all(|c| c == '中'), "did not split a character");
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
        let denied = advice(None, "", "https://api.deepseek.com/beta", "m", Some(&Error::Denied("net:api.deepseek.com".into())));
        assert!(denied.contains("设置 › 插件"), "{denied}");
        let timeout = advice(None, "", "e", "m", Some(&Error::Failed("operation timed out".into())));
        assert!(timeout.contains("超时"), "{timeout}");
        // 被取消不提示。
        assert!(advice(None, "", "e", "m", Some(&Error::Cancelled)).is_empty());
    }

    #[test]
    fn a_short_suggestion_is_not_cut() {
        assert_eq!(clean("x = 1"), "x = 1");
        assert_eq!(clean(&"a".repeat(MAX_INSERT_CHARS + 100)).chars().count(), MAX_INSERT_CHARS);
    }
}


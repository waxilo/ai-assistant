//! 豆包 SSE 帧 → 统一增量。
//!
//! 真实结构是三层「JSON 字符串套娃」：
//! `{"event_data":"<json string>","event_type":N}`，
//! `event_data.message` 也可能是字符串，`message.content` 同样是字符串
//! （`{"text":"..."}` / `{"think":"..."}`）。
//!
//! 事件：2001 CMPL / 2002 ACK / 2003 FIN / 2005 ERR / 2010·2011 元数据。
//! 内容：10000·2001·2003 正文，2008·10040 思考，2002 消息 id（忽略）。

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum Delta {
    Text(String),
    Think(String),
    /// 错误码来自上游（HTTP 状态用 0 表示），用于冷却/失效分类。
    Error { code: i64, message: String },
    End,
}

pub fn parse(data: &str) -> Vec<Delta> {
    let data = data.trim();
    if data.is_empty() {
        return Vec::new();
    }
    if data == "[DONE]" {
        return vec![Delta::End];
    }
    let Ok(mut node) = serde_json::from_str::<Value>(data) else {
        return Vec::new();
    };

    if let Some(code) = num(&node, "error_code") {
        return vec![Delta::Error { code, message: error_text(&node) }];
    }
    let event_type = num(&node, "event_type").unwrap_or(0);
    if event_type == 2003 {
        return vec![Delta::End];
    }
    if event_type == 2005 {
        return vec![Delta::Error { code: event_type, message: error_text(&node) }];
    }
    if event_type != 0 && event_type != 2001 {
        return Vec::new();
    }

    if let Some(inner) = unwrap_json(node.get("event_data")) {
        node = inner;
    }
    let mut msg = node.clone();
    if let Some(inner) = unwrap_json(node.get("message")) {
        msg = inner;
    }
    let content_type = num(&msg, "content_type")
        .or_else(|| num(&node, "content_type"))
        .unwrap_or(0);

    let mut content = msg.clone();
    if let Some(inner) = unwrap_json(msg.get("content")) {
        content = inner;
    }

    let raw_text = msg
        .get("content")
        .and_then(|v| v.as_str())
        .filter(|s| !s.starts_with('{') && !s.starts_with('['))
        .unwrap_or("");
    let text = content
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or(raw_text)
        .to_string();
    let think = content
        .get("think")
        .and_then(|v| v.as_str())
        .or_else(|| content.get("finish_title").and_then(|v| v.as_str()))
        .unwrap_or("")
        .to_string();

    if !text.is_empty() {
        return vec![match content_type {
            2008 | 10040 | 10041 => Delta::Think(text),
            _ => Delta::Text(text),
        }];
    }
    if !think.is_empty() {
        return vec![Delta::Think(think)];
    }
    Vec::new()
}

fn num(v: &Value, key: &str) -> Option<i64> {
    let x = v.get(key)?;
    x.as_i64()
        .or_else(|| x.as_u64().map(|n| n as i64))
        .or_else(|| x.as_str().and_then(|s| s.parse().ok()))
}

fn unwrap_json(v: Option<&Value>) -> Option<Value> {
    match v? {
        Value::String(s) => serde_json::from_str::<Value>(s).ok(),
        Value::Object(_) | Value::Array(_) => v.cloned(),
        _ => None,
    }
}

fn error_text(v: &Value) -> String {
    if let Some(s) = v.get("error_msg").and_then(|x| x.as_str()) {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    for key in ["message", "msg", "error", "data"] {
        if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    v.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(event_data: &str, event_type: i64) -> String {
        serde_json::json!({ "event_data": event_data, "event_id": "0", "event_type": event_type })
            .to_string()
    }

    #[test]
    fn fin_is_end() {
        assert_eq!(parse(r#"{"event_type":2003}"#), vec![Delta::End]);
    }

    #[test]
    fn text_content_nested_strings() {
        let inner = serde_json::json!({
            "message": serde_json::json!({
                "content_type": 10000,
                "content": serde_json::json!({ "text": "你好" }).to_string()
            }).to_string()
        })
        .to_string();
        let data = frame(&inner, 2001);
        assert_eq!(parse(&data), vec![Delta::Text("你好".into())]);
    }

    #[test]
    fn think_content() {
        let inner = serde_json::json!({
            "message": {
                "content_type": 2008,
                "content": { "text": "思考中" }
            }
        })
        .to_string();
        let data = frame(&inner, 2001);
        assert_eq!(parse(&data), vec![Delta::Think("思考中".into())]);
    }

    #[test]
    fn ack_is_ignored() {
        let inner = serde_json::json!({ "message_id": "1", "event_type": 2002 }).to_string();
        assert!(parse(&frame(&inner, 2002)).is_empty());
    }

    #[test]
    fn stream_error_has_code() {
        let d = parse(r#"{"error_code":710020202,"error_msg":"common invalid param"}"#);
        assert_eq!(
            d,
            vec![Delta::Error { code: 710020202, message: "common invalid param".into() }]
        );
    }

    #[test]
    fn unknown_shape_is_ignored_not_fatal() {
        assert!(parse("not json").is_empty());
        assert!(parse(r#"{"event_type":2011}"#).is_empty());
    }
}

//! `POST /v1/responses`：Responses API 请求转成 Chat 消息，响应事件流由豆包增量翻译而来。
//!
//! 豆包网页协议 `/chat/completion` 是纯文本对话（没有 tools / function_call），
//! 因此这一层做单向往返：请求里的 `instructions` / `input`（字符串或消息数组）转成
//! 角色消息交给上游，响应按 OpenAI Responses 的 SSE 事件序列输出文本消息。
//! `tools` 等字段被丢弃；历史里的 `function_call` / `function_call_output` 降级为
//! 文本消息保留上下文。

use crate::doubao::sse::Delta;
use serde_json::{json, Map, Value};

/// 请求解析结果。
#[derive(Debug, Clone)]
pub struct ResponsesReq {
    /// 客户端传的 model（空表示用设置里的默认模型）
    pub model: String,
    pub stream: bool,
    pub messages: Vec<Value>,
}

/// 把 Responses 请求体解析成 Chat 消息；失败返回可直接回给客户端的错误。
pub fn parse_request(body: &[u8]) -> Result<ResponsesReq, String> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| format!("请求体不是合法 JSON：{e}"))?;
    let src = v
        .as_object()
        .ok_or_else(|| "请求体必须是 JSON 对象".to_string())?;
    let model = src
        .get("model")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let stream = src.get("stream").and_then(|x| x.as_bool()).unwrap_or(false);
    let messages = to_messages(src);
    if messages.is_empty() {
        return Err("input 不能为空".into());
    }
    Ok(ResponsesReq {
        model,
        stream,
        messages,
    })
}

fn to_messages(src: &Map<String, Value>) -> Vec<Value> {
    let mut msgs = Vec::new();
    if let Some(ins) = src.get("instructions").and_then(|x| x.as_str()) {
        if !ins.trim().is_empty() {
            msgs.push(json!({"role": "system", "content": ins}));
        }
    }
    match src.get("input") {
        Some(Value::String(s)) => {
            if !s.trim().is_empty() {
                msgs.push(json!({"role": "user", "content": s}));
            }
        }
        Some(Value::Array(items)) => {
            for it in items {
                if let Some(m) = translate_item(it) {
                    msgs.push(m);
                }
            }
        }
        _ => {}
    }
    msgs
}

fn translate_item(it: &Value) -> Option<Value> {
    let ty = it.get("type").and_then(|x| x.as_str()).unwrap_or("");
    match ty {
        "message" => translate_message(it),
        "function_call" => {
            let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let args = match it.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => String::new(),
            };
            Some(json!({
                "role": "assistant",
                "content": format!("[调用工具 {name}] {args}")
            }))
        }
        "function_call_output" => {
            let call_id = it.get("call_id").and_then(|x| x.as_str()).unwrap_or("");
            let out = flatten_output(it.get("output"));
            Some(json!({
                "role": "user",
                "content": format!("[工具结果 {call_id}]\n{out}")
            }))
        }
        // 有些客户端省略 type，直接给 role + content
        "" => translate_message(it),
        _ => None,
    }
}

fn translate_message(it: &Value) -> Option<Value> {
    let role = it
        .get("role")
        .and_then(|x| x.as_str())
        .unwrap_or("user");
    let role = if role.eq_ignore_ascii_case("developer") {
        "system"
    } else {
        role
    };
    let content = flatten_content(it.get("content"));
    if content.trim().is_empty() {
        return None;
    }
    Some(json!({"role": role, "content": content}))
}

fn flatten_content(c: Option<&Value>) -> String {
    match c {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out: Vec<String> = Vec::new();
            for p in parts {
                let ty = p.get("type").and_then(|x| x.as_str()).unwrap_or("");
                if matches!(ty, "input_text" | "output_text" | "text") {
                    if let Some(t) = p.get("text").and_then(|x| x.as_str()) {
                        out.push(t.to_string());
                    }
                } else if ty == "input_image" {
                    out.push("[图片]".to_string());
                }
            }
            out.join("")
        }
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn flatten_output(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

/// 粗略估算 prompt tokens（与 Chat 网关的 usage 估算同一口径）。
pub fn estimate_prompt_tokens(messages: &[Value]) -> u64 {
    let bytes: usize = messages
        .iter()
        .map(|m| m.get("content").and_then(|c| c.as_str()).map(str::len).unwrap_or(0))
        .sum();
    (bytes as u64 / 4).max(1)
}

struct TextItem {
    id: String,
    index: usize,
    text: String,
}

/// 豆包增量 → Responses SSE 事件流翻译器。
pub struct Translate {
    response_id: String,
    model: String,
    created_at: i64,
    seq: u64,
    next_index: usize,
    opened: bool,
    text: Option<TextItem>,
    output: Vec<Value>,
    usage: Option<Value>,
    prompt_tokens: u64,
    output_bytes: usize,
    think_bytes: usize,
    final_response: Option<Value>,
}

impl Translate {
    pub fn new(model: &str, prompt_tokens: u64) -> Self {
        Self {
            response_id: format!("resp_{}", short_id()),
            model: model.to_string(),
            created_at: now_secs(),
            seq: 0,
            next_index: 0,
            opened: false,
            text: None,
            output: Vec::new(),
            usage: None,
            prompt_tokens,
            output_bytes: 0,
            think_bytes: 0,
            final_response: None,
        }
    }

    pub fn opened(&self) -> bool {
        self.opened
    }

    pub fn final_response(&self) -> Option<&Value> {
        self.final_response.as_ref()
    }

    pub fn has_content(&self) -> bool {
        self.output_bytes > 0 || self.think_bytes > 0
    }

    pub fn feed_think(&mut self, s: &str, out: &mut String) {
        if s.is_empty() {
            return;
        }
        // 思考过程不进入 Responses 输出（发一个不合规的 reasoning item 会让客户端校验失败），
        // 但首块思考也算「流已开始」，据此发 created/in_progress 并延迟确认响应头。
        self.open(out);
        self.think_bytes += s.len();
    }

    pub fn feed_text(&mut self, s: &str, out: &mut String) {
        if s.is_empty() {
            return;
        }
        self.open(out);
        if self.text.is_none() {
            let index = self.take_index();
            let id = format!("msg_{}", short_id());
            self.emit(
                out,
                "response.output_item.added",
                json!({
                    "output_index": index,
                    "item": {
                        "id": id, "type": "message", "status": "in_progress",
                        "role": "assistant", "content": []
                    }
                }),
            );
            self.emit(
                out,
                "response.content_part.added",
                json!({
                    "item_id": id, "output_index": index, "content_index": 0,
                    "part": { "type": "output_text", "text": "", "annotations": [] }
                }),
            );
            self.text = Some(TextItem {
                id,
                index,
                text: String::new(),
            });
        }
        let t = self.text.as_mut().expect("刚插入");
        t.text.push_str(s);
        self.output_bytes += s.len();
        let (id, index) = (t.id.clone(), t.index);
        self.emit(
            out,
            "response.output_text.delta",
            json!({
                "item_id": id, "output_index": index, "content_index": 0,
                "delta": s, "logprobs": []
            }),
        );
    }

    /// 正常结束：关闭文本 item，发 `response.completed`。
    pub fn finish(&mut self, out: &mut String) {
        self.open(out);
        self.close_text(out);
        let usage = json!({
            "input_tokens": self.prompt_tokens,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": (self.think_bytes + self.output_bytes) as u64 / 4 + 1,
            "output_tokens_details": { "reasoning_tokens": self.think_bytes as u64 / 4 },
            "total_tokens": self.prompt_tokens
                + (self.think_bytes + self.output_bytes) as u64 / 4 + 1,
        });
        self.usage = Some(usage);
        let response = self.build_response("completed", Value::Null, Value::Null);
        self.emit(out, "response.completed", json!({ "response": response.clone() }));
        self.final_response = Some(response);
    }

    /// 中途失败：客户端已收到 200 时必须给一个终止事件（`response.failed`）。
    pub fn fail(&mut self, out: &mut String, message: &str, code: i64) {
        self.open(out);
        self.close_text(out);
        let err = json!({
            "code": if code == 0 { "upstream_error".to_string() } else { code.to_string() },
            "message": message
        });
        let response = self.build_response("failed", Value::Null, err);
        self.emit(out, "response.failed", json!({ "response": response.clone() }));
        self.final_response = Some(response);
    }

    fn emit(&mut self, out: &mut String, ty: &str, mut data: Value) {
        if let Some(o) = data.as_object_mut() {
            o.insert("type".into(), json!(ty));
            o.insert("sequence_number".into(), json!(self.seq));
        }
        self.seq += 1;
        out.push_str(&format!(
            "event: {ty}\ndata: {}\n\n",
            serde_json::to_string(&data).unwrap_or_default()
        ));
    }

    fn open(&mut self, out: &mut String) {
        if self.opened {
            return;
        }
        self.opened = true;
        self.emit(
            out,
            "response.created",
            json!({ "response": self.build_response("in_progress", Value::Null, Value::Null) }),
        );
        self.emit(
            out,
            "response.in_progress",
            json!({ "response": self.build_response("in_progress", Value::Null, Value::Null) }),
        );
    }

    fn take_index(&mut self) -> usize {
        let i = self.next_index;
        self.next_index += 1;
        i
    }

    fn close_text(&mut self, out: &mut String) {
        let Some(t) = self.text.take() else { return };
        self.emit(
            out,
            "response.output_text.done",
            json!({
                "item_id": t.id, "output_index": t.index, "content_index": 0, "text": t.text
            }),
        );
        self.emit(
            out,
            "response.content_part.done",
            json!({
                "item_id": t.id, "output_index": t.index, "content_index": 0,
                "part": { "type": "output_text", "text": t.text, "annotations": [] }
            }),
        );
        let item = json!({
            "id": t.id, "type": "message", "status": "completed", "role": "assistant",
            "content": [{ "type": "output_text", "text": t.text, "annotations": [] }]
        });
        self.emit(
            out,
            "response.output_item.done",
            json!({ "output_index": t.index, "item": item }),
        );
        self.output.push(item);
    }

    fn build_response(&self, status: &str, incomplete: Value, error: Value) -> Value {
        json!({
            "id": self.response_id,
            "object": "response",
            "created_at": self.created_at,
            "status": status,
            "model": self.model,
            "output": self.output,
            "usage": self.usage.clone().unwrap_or(Value::Null),
            "error": error,
            "incomplete_details": incomplete,
            "instructions": Value::Null,
            "metadata": {},
            "parallel_tool_calls": true,
            "previous_response_id": Value::Null,
            "reasoning": { "effort": Value::Null, "summary": Value::Null },
            "store": false,
            "temperature": Value::Null,
            "text": { "format": { "type": "text" } },
            "tool_choice": "auto",
            "tools": [],
            "top_p": Value::Null,
        })
    }
}

/// 应用一个豆包增量到翻译器（网关流式/非流式共用）。
pub fn feed(tr: &mut Translate, d: Delta, out: &mut String) {
    match d {
        Delta::Text(t) => tr.feed_text(&t, out),
        Delta::Think(t) => tr.feed_think(&t, out),
        Delta::Error { .. } | Delta::End => {}
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_req(body: &str) -> ResponsesReq {
        parse_request(body.as_bytes()).expect("应能解析")
    }

    fn events(sse: &str) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for block in sse.split("\n\n") {
            let mut ty = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(t) = line.strip_prefix("event: ") {
                    ty = Some(t.to_string());
                }
                if let Some(d) = line.strip_prefix("data: ") {
                    data = serde_json::from_str::<Value>(d).ok();
                }
            }
            if let (Some(t), Some(d)) = (ty, data) {
                out.push((t, d));
            }
        }
        out
    }

    fn translate_text(parts: &[&str]) -> Vec<(String, Value)> {
        let mut t = Translate::new("doubao", 10);
        let mut out = String::new();
        for p in parts {
            t.feed_text(p, &mut out);
        }
        t.finish(&mut out);
        events(&out)
    }

    #[test]
    fn instructions_become_system_and_string_input_becomes_user() {
        let r = parse_req(r#"{"model":"m","instructions":"You are Codex.","input":"hi"}"#);
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.messages[0]["role"], "system");
        assert_eq!(r.messages[0]["content"], "You are Codex.");
        assert_eq!(r.messages[1]["role"], "user");
        assert_eq!(r.messages[1]["content"], "hi");
        assert!(!r.stream);
    }

    #[test]
    fn array_input_and_content_parts_are_flattened() {
        let r = parse_req(
            r#"{"model":"m","stream":true,"input":[
                {"type":"message","role":"user","content":[{"type":"input_text","text":"hello "},{"type":"input_text","text":"world"}]},
                {"type":"message","role":"developer","content":"be terse"},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}
            ]}"#,
        );
        assert!(r.stream);
        assert_eq!(r.messages[0]["content"], "hello world");
        assert_eq!(r.messages[1]["role"], "system");
        assert_eq!(r.messages[2]["role"], "assistant");
    }

    #[test]
    fn function_call_history_is_kept_as_text() {
        let r = parse_req(
            r#"{"input":[
                {"type":"function_call","name":"shell","arguments":"{\"command\":[\"ls\"]}","call_id":"c1"},
                {"type":"function_call_output","call_id":"c1","output":"a.txt"}
            ]}"#,
        );
        assert_eq!(r.messages[0]["role"], "assistant");
        assert!(r.messages[0]["content"].as_str().unwrap().contains("shell"));
        assert_eq!(r.messages[1]["role"], "user");
        assert!(r.messages[1]["content"].as_str().unwrap().contains("a.txt"));
    }

    #[test]
    fn reasoning_items_and_tools_are_dropped() {
        let r = parse_req(
            r#"{"input":[
                {"type":"reasoning","summary":[]},
                {"type":"message","role":"user","content":"hi"}
            ],"tools":[{"type":"function","name":"shell"}]}"#,
        );
        assert_eq!(r.messages.len(), 1);
        let v: Value = serde_json::from_str(r#"{"tools":[{"type":"function","name":"shell"}]}"#).unwrap();
        assert!(v.is_object());
    }

    #[test]
    fn empty_or_malformed_request_is_rejected() {
        assert!(parse_request(b"not json").is_err());
        assert!(parse_request(b"[1,2]").is_err());
        assert!(parse_request(br#"{"model":"m","input":[]}"#).is_err());
        assert!(parse_request(br#"{"model":"m"}"#).is_err());
    }

    #[test]
    fn text_stream_is_the_documented_event_sequence() {
        let ev = translate_text(&["Hi", " there"]);
        let types: Vec<&str> = ev.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(
            types,
            vec![
                "response.created",
                "response.in_progress",
                "response.output_item.added",
                "response.content_part.added",
                "response.output_text.delta",
                "response.output_text.delta",
                "response.output_text.done",
                "response.content_part.done",
                "response.output_item.done",
                "response.completed",
            ]
        );
    }

    #[test]
    fn sequence_numbers_are_dense_and_match_event_type() {
        let ev = translate_text(&["Hi", " there"]);
        for (i, (ty, d)) in ev.iter().enumerate() {
            assert_eq!(d["sequence_number"], i);
            assert_eq!(d["type"], ty.as_str());
        }
    }

    #[test]
    fn completed_carries_full_output_and_usage() {
        let ev = translate_text(&["Hello", " world"]);
        let (_, done) = ev.last().unwrap();
        assert_eq!(done["response"]["status"], "completed");
        assert_eq!(done["response"]["output"][0]["content"][0]["text"], "Hello world");
        assert_eq!(done["response"]["usage"]["input_tokens"], 10);
        assert!(done["response"]["usage"]["output_tokens"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn think_deltas_open_stream_without_text_events() {
        let mut t = Translate::new("doubao", 5);
        let mut out = String::new();
        t.feed_think("thinking...", &mut out);
        t.feed_text("answer", &mut out);
        t.finish(&mut out);
        let ev = events(&out);
        let types: Vec<&str> = ev.iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(types[0], "response.created");
        assert_eq!(types[1], "response.in_progress");
        assert_eq!(types[2], "response.output_item.added");
        assert!(!types.iter().any(|t| t.contains("reasoning")));
        let (_, done) = ev.last().unwrap();
        assert_eq!(done["response"]["output"][0]["content"][0]["text"], "answer");
    }

    #[test]
    fn fail_emits_terminal_response_failed() {
        let mut t = Translate::new("doubao", 5);
        let mut out = String::new();
        t.feed_text("partial", &mut out);
        out.clear();
        t.fail(&mut out, "boom", 500);
        let ev = events(&out);
        let (ty, done) = ev.last().unwrap();
        assert_eq!(ty, "response.failed");
        assert_eq!(done["response"]["status"], "failed");
        assert_eq!(done["response"]["error"]["message"], "boom");
        assert_eq!(done["response"]["output"][0]["content"][0]["text"], "partial");
    }

    #[test]
    fn no_content_does_not_open() {
        let mut t = Translate::new("doubao", 5);
        let mut out = String::new();
        feed(&mut t, Delta::End, &mut out);
        assert!(!t.opened());
        assert!(!t.has_content());
    }
}

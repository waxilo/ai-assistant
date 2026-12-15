//! 对外 OpenAI 兼容网关。上游是豆包网页协议的纯 HTTP SSE。

mod auth;
mod responses;

use serde_json::{json, Value};
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager};

use crate::doubao::sse::Delta;
use crate::doubao::{self, catalog, client, protocol, State};
use crate::httpsrv::{self, HeadRead, Request};
use crate::logs;

/// 同一请求最多试几个账号（与 workbuddy2api 一致）。
const FAILOVER_MAX_TRIES: usize = 3;

pub fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let mut listener: Option<TcpListener> = None;
        let mut bound_port = 0u16;
        let mut bound_all = false;

        loop {
            let state = app.state::<Arc<State>>().inner().clone();
            let (enabled, port, bind_all) = {
                let s = state.settings.lock().unwrap();
                (s.gateway_enabled, s.gateway_port, s.bind_all)
            };

            if !enabled {
                listener = None;
                let mut g = state.gateway.lock().unwrap();
                g.running = false;
                g.port = 0;
                g.last_error.clear();
                drop(g);
                std::thread::sleep(Duration::from_millis(400));
                continue;
            }

            if listener.is_none() || bound_port != port || bound_all != bind_all {
                listener = None;
                let addr = if bind_all {
                    format!("0.0.0.0:{port}")
                } else {
                    format!("127.0.0.1:{port}")
                };
                match TcpListener::bind(&addr) {
                    Ok(l) => {
                        let _ = l.set_nonblocking(true);
                        listener = Some(l);
                        bound_port = port;
                        bound_all = bind_all;
                        let mut g = state.gateway.lock().unwrap();
                        g.running = true;
                        g.port = port;
                        g.last_error.clear();
                        drop(g);
                        logs::push(
                            &state.dir,
                            logs::CAT_SYSTEM,
                            "",
                            &format!("网关已监听 {addr}"),
                            true,
                        );
                    }
                    Err(e) => {
                        let mut g = state.gateway.lock().unwrap();
                        g.running = false;
                        g.last_error = e.to_string();
                        drop(g);
                        logs::push(
                            &state.dir,
                            logs::CAT_SYSTEM,
                            "",
                            &format!("监听 {addr} 失败：{e}"),
                            false,
                        );
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                }
            }

            match listener.as_ref().unwrap().accept() {
                Ok((stream, _)) => {
                    let app2 = app.clone();
                    std::thread::spawn(move || handle_conn(stream, app2));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    listener = None;
                }
            }
        }
    });
}

fn handle_conn(stream: TcpStream, app: AppHandle) {
    let state = app.state::<Arc<State>>().inner().clone();
    serve(stream, &state);
}

fn serve(mut stream: TcpStream, state: &Arc<State>) {
    if httpsrv::configure_conn(&stream).is_err() {
        return;
    }
    let (req, buf) = match httpsrv::read_head(&mut stream) {
        HeadRead::Ready(r, b) => (r, b),
        _ => {
            respond_json(
                &mut stream,
                400,
                &error_body("无法解析请求", "invalid_request_error"),
            );
            return;
        }
    };

    if req.path() == "/healthz" {
        respond_json(&mut stream, 200, &json!({"ok": true}));
        return;
    }

    let key = state.settings.lock().unwrap().gateway_api_key.clone();
    let given = auth::extract_key(&req).unwrap_or("");
    if !auth::key_matches(&key, given) {
        respond_json(
            &mut stream,
            401,
            &error_body("API Key 无效", "authentication_error"),
        );
        return;
    }

    match (req.method.as_str(), req.path()) {
        ("GET", "/v1/models") => list_models(&mut stream),
        ("POST", "/v1/chat/completions") => {
            chat(&mut stream, state, &req, &buf);
        }
        ("POST", "/v1/responses") => responses_api(&mut stream, state, &req, &buf),
        _ => respond_json(&mut stream, 404, &error_body("Not Found", "invalid_request_error")),
    }
}

fn list_models(stream: &mut TcpStream) {
    let data: Vec<Value> = catalog::models()
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": 0,
                "owned_by": "doubao2api"
            })
        })
        .collect();
    respond_json(stream, 200, &json!({"object": "list", "data": data}));
}

fn chat(
    stream: &mut TcpStream,
    state: &Arc<State>,
    req: &Request,
    buf: &[u8],
) {
    let body: Value = match serde_json::from_slice(req.body(buf)) {
        Ok(v) => v,
        Err(e) => {
            respond_json(
                stream,
                400,
                &error_body(&format!("请求体不是合法 JSON：{e}"), "invalid_request_error"),
            );
            return;
        }
    };

    let settings = state.settings.lock().unwrap().clone();
    let model = body["model"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&settings.default_model)
        .to_string();
    let want_stream = body["stream"].as_bool().unwrap_or(false);
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    if messages.is_empty() {
        respond_json(
            stream,
            400,
            &error_body("messages 不能为空", "invalid_request_error"),
        );
        return;
    }

    if let Err(e) = protocol::flatten_messages(&messages) {
        respond_json(stream, 400, &error_body(&e, "invalid_request_error"));
        return;
    }

    if want_stream {
        stream_chat(stream, state, &model, &messages);
    } else {
        aggregate_chat(stream, state, &model, &messages);
    }
}

/// 这个错误值不值得换号重发。参数/内容类错误换号也没用。
fn worth_retry(code: i64, message: &str) -> bool {
    if matches!(code, 400 | 413 | 422 | 710020202) {
        return false;
    }
    if (400..500).contains(&code) && !matches!(code, 401 | 403 | 429) {
        return false;
    }
    let m = message.to_ascii_lowercase();
    !m.contains("invalid param")
}

fn error_status(code: i64) -> u16 {
    match code {
        401 | 403 | 710012001 => 401,
        429 | 710022002 => 429,
        _ => 502,
    }
}

fn chunk(id: &str, created: i64, model: &str, delta: Value, finish: Option<&str>) -> String {
    let v = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
    });
    format!("data: {v}\n\n")
}

fn stream_chat(
    stream: &mut TcpStream,
    state: &Arc<State>,
    model: &str,
    messages: &[Value],
) {
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4().simple());
    let created = chrono::Utc::now().timestamp();
    let mut ban: Vec<String> = Vec::new();
    let mut last: Option<(i64, String)> = None;
    let mut had_candidate = false;

    for attempt in 0..FAILOVER_MAX_TRIES {
        let Some(account) = doubao::pick_account_excluding(state, &ban) else {
            break;
        };
        had_candidate = true;

        // 首个内容到达前不写任何字节，失败才能静默换号。
        let mut committed = false;
        let mut aborted = false;
        let mut failed = false;
        let mut wrote_error = false;
        let mut err_code = 0i64;
        let mut err_msg = String::new();

        let result = client::chat_account(&account, model, messages, &mut |d| {
            if aborted {
                return;
            }
            match d {
                Delta::Text(t) => {
                    if !committed {
                        if httpsrv::write_head(
                            stream,
                            200,
                            "text/event-stream",
                            &[("X-Accel-Buffering".to_string(), "no".to_string())],
                        )
                        .is_err()
                        {
                            aborted = true;
                            return;
                        }
                        let _ = httpsrv::write_chunk(
                            stream,
                            chunk(
                                &id,
                                created,
                                model,
                                json!({"role":"assistant","content":""}),
                                None,
                            )
                            .as_bytes(),
                        );
                        committed = true;
                    }
                    aborted = httpsrv::write_chunk(
                        stream,
                        chunk(&id, created, model, json!({"content": t}), None).as_bytes(),
                    )
                    .is_err();
                }
                Delta::Think(t) => {
                    if !committed {
                        if httpsrv::write_head(
                            stream,
                            200,
                            "text/event-stream",
                            &[("X-Accel-Buffering".to_string(), "no".to_string())],
                        )
                        .is_err()
                        {
                            aborted = true;
                            return;
                        }
                        let _ = httpsrv::write_chunk(
                            stream,
                            chunk(
                                &id,
                                created,
                                model,
                                json!({"role":"assistant","content":""}),
                                None,
                            )
                            .as_bytes(),
                        );
                        committed = true;
                    }
                    aborted = httpsrv::write_chunk(
                        stream,
                        chunk(&id, created, model, json!({"reasoning_content": t}), None).as_bytes(),
                    )
                    .is_err();
                }
                Delta::Error { code, message } => {
                    failed = true;
                    err_code = code;
                    err_msg = message.clone();
                    if committed {
                        wrote_error = true;
                        let ev =
                            json!({"error":{"message":message,"type":"upstream_error","code":code}});
                        let _ = httpsrv::write_chunk(stream, format!("data: {ev}\n\n").as_bytes());
                    }
                }
                Delta::End => {}
            }
        });
        if let Err(e) = result {
            failed = true;
            err_code = 0;
            err_msg = e;
        }
        if aborted {
            return;
        }

        if committed {
            if failed {
                doubao::note_failure(state, &account.id, err_code, &err_msg);
                logs::push(
                    &state.dir,
                    logs::CAT_API,
                    &account.name,
                    &format!(
                        "{model} 流式中途失败：{}",
                        err_msg.chars().take(200).collect::<String>()
                    ),
                    false,
                );
                if !wrote_error {
                    let ev = json!({"error":{"message":err_msg,"type":"upstream_error","code":err_code}});
                    let _ = httpsrv::write_chunk(stream, format!("data: {ev}\n\n").as_bytes());
                }
            } else {
                doubao::note_success(state, &account.id);
                logs::push(
                    &state.dir,
                    logs::CAT_API,
                    &account.name,
                    &format!("{model} 流式完成"),
                    true,
                );
            }
            let _ = httpsrv::write_chunk(
                stream,
                chunk(&id, created, model, json!({}), Some(if failed { "error" } else { "stop" }))
                    .as_bytes(),
            );
            let _ = httpsrv::write_chunk(stream, b"data: [DONE]\n\n");
            let _ = httpsrv::write_chunk_end(stream);
            return;
        }

        if !failed {
            err_msg = "上游没有返回内容".to_string();
        }
        doubao::note_failure(state, &account.id, err_code, &err_msg);
        let retry = worth_retry(err_code, &err_msg) && attempt + 1 < FAILOVER_MAX_TRIES;
        logs::push(
            &state.dir,
            logs::CAT_API,
            &account.name,
            &format!(
                "{model} 失败：{}（{}）",
                err_msg.chars().take(200).collect::<String>(),
                if retry { "换号重发" } else { "回给客户端" }
            ),
            false,
        );
        last = Some((err_code, err_msg));
        if !retry {
            break;
        }
        ban.push(account.id.clone());
    }

    if !had_candidate {
        respond_json(
            stream,
            503,
            &error_body("没有可用账号（未导入 / 未登录 / 全部冷却）", "insufficient_quota"),
        );
        return;
    }
    let (code, msg) = last.unwrap_or((0, "没有可用账号".to_string()));
    respond_json(stream, error_status(code), &error_body(&msg, "upstream_error"));
}

fn aggregate_chat(
    stream: &mut TcpStream,
    state: &Arc<State>,
    model: &str,
    messages: &[Value],
) {
    let mut ban: Vec<String> = Vec::new();
    let mut last: Option<(i64, String)> = None;
    let mut had_candidate = false;

    for attempt in 0..FAILOVER_MAX_TRIES {
        let Some(account) = doubao::pick_account_excluding(state, &ban) else {
            break;
        };
        had_candidate = true;

        let mut text = String::new();
        let mut think = String::new();
        let mut error: Option<(i64, String)> = None;

        let result = client::chat_account(&account, model, messages, &mut |d| match d {
            Delta::Text(t) => text.push_str(&t),
            Delta::Think(t) => think.push_str(&t),
            Delta::Error { code, message } => {
                if error.is_none() {
                    error = Some((code, message));
                }
            }
            Delta::End => {}
        });
        if let Err(e) = result {
            if error.is_none() {
                error = Some((0, e));
            }
        }
        let has_content = !text.is_empty() || !think.is_empty();

        if let Some((code, message)) = error {
            doubao::note_failure(state, &account.id, code, &message);
            // 已经产出内容就不重发，避免把半截回答重复/拼错。
            let retry =
                !has_content && worth_retry(code, &message) && attempt + 1 < FAILOVER_MAX_TRIES;
            logs::push(
                &state.dir,
                logs::CAT_API,
                &account.name,
                &format!(
                    "{model} 失败：{}（{}）",
                    message.chars().take(200).collect::<String>(),
                    if retry { "换号重发" } else { "回给客户端" }
                ),
                false,
            );
            last = Some((code, message));
            if retry {
                ban.push(account.id.clone());
                continue;
            }
            let (code, message) = last.clone().unwrap();
            respond_json(stream, error_status(code), &error_body(&message, "upstream_error"));
            return;
        }

        if !has_content {
            doubao::note_failure(state, &account.id, 0, "上游没有返回内容");
            let retry = attempt + 1 < FAILOVER_MAX_TRIES;
            logs::push(
                &state.dir,
                logs::CAT_API,
                &account.name,
                &format!(
                    "{model} 没有返回内容（{}）",
                    if retry { "换号重发" } else { "回给客户端" }
                ),
                false,
            );
            last = Some((0, "上游没有返回内容".to_string()));
            if retry {
                ban.push(account.id.clone());
                continue;
            }
            respond_json(stream, 502, &error_body("上游没有返回内容", "upstream_error"));
            return;
        }

        doubao::note_success(state, &account.id);
        logs::push(
            &state.dir,
            logs::CAT_API,
            &account.name,
            &format!("{model} 完成"),
            true,
        );
        let prompt_tokens = think.len() as u64 / 4 + 1;
        let completion_tokens = text.len() as u64 / 4 + 1;
        let mut message = json!({"role":"assistant","content":text});
        if !think.is_empty() {
            message["reasoning_content"] = json!(think);
        }
        let v = json!({
            "id": format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
            "object": "chat.completion",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens + completion_tokens
            }
        });
        respond_json(stream, 200, &v);
        return;
    }

    if !had_candidate {
        respond_json(
            stream,
            503,
            &error_body("没有可用账号（未导入 / 未登录 / 全部冷却）", "insufficient_quota"),
        );
        return;
    }
    let (code, message) = last.unwrap_or((0, "没有可用账号".to_string()));
    respond_json(stream, error_status(code), &error_body(&message, "upstream_error"));
}

/// `POST /v1/responses`：请求转成 Chat 消息，响应按 Responses 事件流输出。
fn responses_api(
    stream: &mut TcpStream,
    state: &Arc<State>,
    req: &Request,
    buf: &[u8],
) {
    let parsed = match responses::parse_request(req.body(buf)) {
        Ok(p) => p,
        Err(e) => {
            respond_json(
                stream,
                400,
                &error_body(&e, "invalid_request_error"),
            );
            return;
        }
    };
    let settings = state.settings.lock().unwrap().clone();
    let model = if parsed.model.trim().is_empty() {
        settings.default_model.clone()
    } else {
        parsed.model.trim().to_string()
    };
    let messages = parsed.messages;
    let prompt_tokens = responses::estimate_prompt_tokens(&messages);
    if parsed.stream {
        stream_responses(stream, state, &model, &messages, prompt_tokens);
    } else {
        aggregate_responses(stream, state, &model, &messages, prompt_tokens);
    }
}

/// Responses 版流式：事件序列由 [`responses::Translate`] 生成，
/// 首个内容到达前不写任何字节，失败才能静默换号。
fn stream_responses(
    stream: &mut TcpStream,
    state: &Arc<State>,
    model: &str,
    messages: &[Value],
    prompt_tokens: u64,
) {
    let mut ban: Vec<String> = Vec::new();
    let mut last: Option<(i64, String)> = None;
    let mut had_candidate = false;

    for attempt in 0..FAILOVER_MAX_TRIES {
        let Some(account) = doubao::pick_account_excluding(state, &ban) else {
            break;
        };
        had_candidate = true;

        let mut committed = false;
        let mut aborted = false;
        let mut failed = false;
        let mut err_code = 0i64;
        let mut err_msg = String::new();
        let mut tr = responses::Translate::new(model, prompt_tokens);

        let result = client::chat_account(&account, model, messages, &mut |d| {
            if aborted {
                return;
            }
            match d {
                Delta::Error { code, message } => {
                    failed = true;
                    err_code = code;
                    err_msg = message.clone();
                }
                Delta::End => {}
                _ => {
                    let mut chunk = String::new();
                    responses::feed(&mut tr, d, &mut chunk);
                    if chunk.is_empty() {
                        return;
                    }
                    if !committed {
                        if httpsrv::write_head(
                            stream,
                            200,
                            "text/event-stream",
                            &[("X-Accel-Buffering".to_string(), "no".to_string())],
                        )
                        .is_err()
                        {
                            aborted = true;
                            return;
                        }
                        committed = true;
                    }
                    if httpsrv::write_chunk(stream, chunk.as_bytes()).is_err() {
                        aborted = true;
                        return;
                    }
                }
            }
        });
        if let Err(e) = result {
            failed = true;
            err_code = 0;
            err_msg = e;
        }
        if aborted {
            return;
        }

        if committed {
            if failed {
                doubao::note_failure(state, &account.id, err_code, &err_msg);
                logs::push(
                    &state.dir,
                    logs::CAT_API,
                    &account.name,
                    &format!(
                        "{model} Responses 流式中途失败：{}",
                        err_msg.chars().take(200).collect::<String>()
                    ),
                    false,
                );
                let mut tail = String::new();
                tr.fail(&mut tail, &err_msg, err_code);
                let _ = httpsrv::write_chunk(stream, tail.as_bytes());
            } else {
                doubao::note_success(state, &account.id);
                logs::push(
                    &state.dir,
                    logs::CAT_API,
                    &account.name,
                    &format!("{model} Responses 流式完成"),
                    true,
                );
                let mut tail = String::new();
                tr.finish(&mut tail);
                let _ = httpsrv::write_chunk(stream, tail.as_bytes());
            }
            let _ = httpsrv::write_chunk_end(stream);
            return;
        }

        if !failed {
            err_msg = "上游没有返回内容".to_string();
        }
        doubao::note_failure(state, &account.id, err_code, &err_msg);
        let retry = worth_retry(err_code, &err_msg) && attempt + 1 < FAILOVER_MAX_TRIES;
        logs::push(
            &state.dir,
            logs::CAT_API,
            &account.name,
            &format!(
                "{model} Responses 失败：{}（{}）",
                err_msg.chars().take(200).collect::<String>(),
                if retry { "换号重发" } else { "回给客户端" }
            ),
            false,
        );
        last = Some((err_code, err_msg));
        if !retry {
            break;
        }
        ban.push(account.id.clone());
    }

    if !had_candidate {
        respond_json(
            stream,
            503,
            &error_body("没有可用账号（未导入 / 未登录 / 全部冷却）", "insufficient_quota"),
        );
        return;
    }
    let (code, msg) = last.unwrap_or((0, "没有可用账号".to_string()));
    respond_json(stream, error_status(code), &error_body(&msg, "upstream_error"));
}

/// Responses 版非流式：聚合成一个 `response` 对象返回。
fn aggregate_responses(
    stream: &mut TcpStream,
    state: &Arc<State>,
    model: &str,
    messages: &[Value],
    prompt_tokens: u64,
) {
    let mut ban: Vec<String> = Vec::new();
    let mut last: Option<(i64, String)> = None;
    let mut had_candidate = false;

    for attempt in 0..FAILOVER_MAX_TRIES {
        let Some(account) = doubao::pick_account_excluding(state, &ban) else {
            break;
        };
        had_candidate = true;

        let mut tr = responses::Translate::new(model, prompt_tokens);
        let mut scratch = String::new();
        let mut error: Option<(i64, String)> = None;

        let result = client::chat_account(&account, model, messages, &mut |d| match d {
            Delta::Error { code, message } => {
                if error.is_none() {
                    error = Some((code, message));
                }
            }
            Delta::End => {}
            _ => responses::feed(&mut tr, d, &mut scratch),
        });
        if let Err(e) = result {
            if error.is_none() {
                error = Some((0, e));
            }
        }
        let has_content = tr.has_content();

        if let Some((code, message)) = error {
            doubao::note_failure(state, &account.id, code, &message);
            let retry = !has_content && worth_retry(code, &message) && attempt + 1 < FAILOVER_MAX_TRIES;
            logs::push(
                &state.dir,
                logs::CAT_API,
                &account.name,
                &format!(
                    "{model} Responses 失败：{}（{}）",
                    message.chars().take(200).collect::<String>(),
                    if retry { "换号重发" } else { "回给客户端" }
                ),
                false,
            );
            last = Some((code, message));
            if retry {
                ban.push(account.id.clone());
                continue;
            }
            let (code, message) = last.clone().unwrap();
            respond_json(stream, error_status(code), &error_body(&message, "upstream_error"));
            return;
        }

        if !has_content {
            doubao::note_failure(state, &account.id, 0, "上游没有返回内容");
            let retry = attempt + 1 < FAILOVER_MAX_TRIES;
            logs::push(
                &state.dir,
                logs::CAT_API,
                &account.name,
                &format!(
                    "{model} Responses 没有返回内容（{}）",
                    if retry { "换号重发" } else { "回给客户端" }
                ),
                false,
            );
            last = Some((0, "上游没有返回内容".to_string()));
            if retry {
                ban.push(account.id.clone());
                continue;
            }
            respond_json(stream, 502, &error_body("上游没有返回内容", "upstream_error"));
            return;
        }

        doubao::note_success(state, &account.id);
        logs::push(
            &state.dir,
            logs::CAT_API,
            &account.name,
            &format!("{model} Responses 完成"),
            true,
        );
        let mut tail = String::new();
        tr.finish(&mut tail);
        let body = tr
            .final_response()
            .cloned()
            .unwrap_or_else(|| json!({"status": "completed"}));
        respond_json(stream, 200, &body);
        return;
    }

    if !had_candidate {
        respond_json(
            stream,
            503,
            &error_body("没有可用账号（未导入 / 未登录 / 全部冷却）", "insufficient_quota"),
        );
        return;
    }
    let (code, message) = last.unwrap_or((0, "没有可用账号".to_string()));
    respond_json(stream, error_status(code), &error_body(&message, "upstream_error"));
}

fn error_body(message: &str, kind: &str) -> Value {
    json!({"error": {"message": message, "type": kind}})
}

fn respond_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap_or_default();
    let _ = stream.flush();
    httpsrv::respond(stream, status, "application/json", &bytes, &[]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn live_state() -> Arc<State> {
        let dir = std::env::temp_dir().join(format!(
            "doubao2api-gw-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let st = Arc::new(State::load(dir));
        st.import_local().expect("导入本机豆包账号");
        st
    }

    /// 在回环连接上跑一次真实网关请求，返回原始 HTTP 响应。
    fn roundtrip(st: &Arc<State>, body: &str) -> String {
        roundtrip_path(st, "/v1/chat/completions", body)
    }

    /// 同上，但指定请求路径（Responses 接口用）。
    fn roundtrip_path(st: &Arc<State>, path: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st2 = st.clone();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            serve(stream, &st2);
        });

        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
        let key = st.settings.lock().unwrap().gateway_api_key.clone();
        let req = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        c.write_all(req.as_bytes()).unwrap();
        let mut out = Vec::new();
        c.read_to_end(&mut out).unwrap();
        server.join().unwrap();
        String::from_utf8_lossy(&out).to_string()
    }

    fn body_of(raw: &str) -> &str {
        raw.split("\r\n\r\n").nth(1).unwrap_or("")
    }

    #[test]
    fn retry_policy() {
        assert!(!worth_retry(710020202, "common invalid param"));
        assert!(!worth_retry(400, "bad request"));
        assert!(!worth_retry(422, "unprocessable"));
        assert!(worth_retry(710012001, "登录已过期"));
        assert!(worth_retry(710022004, "captcha"));
        assert!(worth_retry(429, "rate limit"));
        assert!(worth_retry(0, "connection reset"));
        assert!(worth_retry(502, "bad gateway"));
    }

    /// 把第一个账号的 sessionid 改坏，验证网关仍能静默换号拿到回答。
    fn break_first_account(st: &Arc<State>) {
        let mut accs = st.accounts.lock().unwrap();
        assert!(accs.len() >= 2, "需要至少两个本机账号才能验证切号");
        accs[0].session_id = "invalid-session-for-failover-test".into();
        accs[0].status = "ready".into();
        accs[0].cooldown_until = 0;
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_failover_non_stream() {
        let st = live_state();
        break_first_account(&st);
        let raw = roundtrip(
            &st,
            r#"{"model":"doubao","messages":[{"role":"user","content":"只回复两个字：正常"}]}"#,
        );
        assert!(raw.starts_with("HTTP/1.1 200"), "{}", &raw[..raw.len().min(200)]);
        let v: Value = serde_json::from_str(body_of(&raw)).expect("JSON 响应");
        let text = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        eprintln!("failover non-stream text={text}");
        assert!(!text.is_empty());
        assert!(
            logs::entries(&st.dir).iter().any(|e| e.message.contains("换号重发")),
            "应记录换号重发"
        );
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_failover_stream() {
        let st = live_state();
        break_first_account(&st);
        let raw = roundtrip(
            &st,
            r#"{"model":"doubao","stream":true,"messages":[{"role":"user","content":"只回复两个字：正常"}]}"#,
        );
        assert!(raw.starts_with("HTTP/1.1 200"), "{}", &raw[..raw.len().min(200)]);
        assert!(raw.contains("chat.completion.chunk"));
        assert!(raw.contains("[DONE]"));
        assert!(!raw.contains("upstream_error"));
        assert!(
            logs::entries(&st.dir).iter().any(|e| e.message.contains("换号重发")),
            "应记录换号重发"
        );
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_gateway_non_stream() {
        let st = live_state();
        let raw = roundtrip(
            &st,
            r#"{"model":"doubao","messages":[{"role":"user","content":"只回复两个字：正常"}]}"#,
        );
        let v: Value = serde_json::from_str(body_of(&raw)).expect("JSON 响应");
        assert_eq!(v["object"], "chat.completion");
        let text = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
        eprintln!("non-stream text={text}");
        assert!(!text.is_empty());
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_gateway_stream() {
        let st = live_state();
        let raw = roundtrip(
            &st,
            r#"{"model":"doubao","stream":true,"messages":[{"role":"user","content":"只回复两个字：正常"}]}"#,
        );
        assert!(raw.contains("chat.completion.chunk"), "{}", &raw[..raw.len().min(300)]);
        assert!(raw.contains("[DONE]"));
        assert!(!raw.contains("upstream_error"), "{}", &raw[..raw.len().min(300)]);
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_responses_non_stream() {
        let st = live_state();
        let raw = roundtrip_path(
            &st,
            "/v1/responses",
            r#"{"model":"doubao","input":"只回复两个字：正常"}"#,
        );
        assert!(raw.starts_with("HTTP/1.1 200"), "{}", &raw[..raw.len().min(300)]);
        let v: Value = serde_json::from_str(body_of(&raw)).expect("JSON 响应");
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        let text = v["output"][0]["content"][0]["text"].as_str().unwrap_or("");
        eprintln!("responses non-stream text={text}");
        assert!(!text.is_empty(), "{}", &raw[..raw.len().min(600)]);
        let _ = std::fs::remove_dir_all(&st.dir);
    }

    #[test]
    #[ignore = "真实调用豆包上游"]
    fn real_responses_stream() {
        let st = live_state();
        let raw = roundtrip_path(
            &st,
            "/v1/responses",
            r#"{"model":"doubao","stream":true,"input":"只回复两个字：正常"}"#,
        );
        assert!(raw.starts_with("HTTP/1.1 200"), "{}", &raw[..raw.len().min(300)]);
        for ev in [
            "response.created",
            "response.output_item.added",
            "response.output_text.delta",
            "response.output_text.done",
            "response.completed",
        ] {
            assert!(raw.contains(ev), "缺少事件 {ev}：{}", &raw[..raw.len().min(600)]);
        }
        assert!(!raw.contains("response.failed"), "{}", &raw[..raw.len().min(600)]);
        let _ = std::fs::remove_dir_all(&st.dir);
    }
}

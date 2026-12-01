use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use povo_core::{PovoAiChatRequest, PovoClient, PovoError};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::session::persist_client_session;

const MAX_THREADS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarnessMode {
    Auto,
    Stateless,
}

impl HarnessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            HarnessMode::Auto => "auto",
            HarnessMode::Stateless => "stateless",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConversationThread {
    model: String,
    transcript: Vec<(String, String)>,
    context_id: String,
    last_used: u64,
}

pub struct AppState {
    pub client: Arc<PovoClient>,
    pub session_path: Option<PathBuf>,
    pub api_key: Option<String>,
    pub mode: HarnessMode,
    pub threads: Mutex<Vec<ConversationThread>>,
}

struct HttpRequest {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Deserialize)]
struct OpenAiMessage {
    role: String,
    content: Value,
}

#[derive(Deserialize, Default)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
struct OpenAiChatRequest {
    #[serde(default)]
    model: String,
    messages: Vec<OpenAiMessage>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    stream_options: Option<StreamOptions>,
    #[serde(default)]
    context_id: String,
    #[serde(default)]
    feature_id: String,
    #[serde(default)]
    search_web: bool,
    #[serde(default)]
    deep_research: bool,
    #[serde(default)]
    ephemeral: Option<bool>,
}

#[derive(Deserialize)]
struct NativeChatRequest {
    prompt: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    context_id: String,
    #[serde(default)]
    feature_id: String,
    #[serde(default)]
    search_web: bool,
    #[serde(default)]
    deep_research: bool,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    ephemeral: bool,
    #[serde(default)]
    request_type: String,
    #[serde(default)]
    conversation_type: String,
}

pub fn serve(
    client: Arc<PovoClient>,
    host: &str,
    port: u16,
    session_path: Option<PathBuf>,
    mode: HarnessMode,
) -> std::io::Result<()> {
    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr)?;
    let state = Arc::new(AppState {
        client,
        session_path,
        api_key: std::env::var("POVO_AI_API_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        mode,
        threads: Mutex::new(Vec::new()),
    });
    eprintln!(
        "povo-ai server listening on http://{addr} (mode: {})",
        mode.as_str()
    );
    let keepalive_state = Arc::clone(&state);
    std::thread::spawn(move || run_keepalive_loop(keepalive_state));
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let st = Arc::clone(&state);
                std::thread::spawn(move || handle_connection(stream, st));
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

fn run_keepalive_loop(state: Arc<AppState>) {
    if state.client.ai_refresh_cookie().is_none()
        && state.client.auth_token().is_some()
        && state.client.ai_landing_json(true).is_ok()
    {
        if let Some(ref p) = state.session_path {
            persist_client_session(p, &state.client);
        }
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
        let now = epoch_secs() as i64;
        if let Some(exp) = state.client.expires_at() {
            let remaining = exp - now;
            if remaining > 0 && remaining <= 240 {
                match state.client.refresh_token() {
                    Ok(_) => {
                        if let Some(ref p) = state.session_path {
                            persist_client_session(p, &state.client);
                        }
                        eprintln!("povo-ai keepalive: refreshed auth_token (exp was in {remaining}s)");
                    }
                    Err(e) => {
                        eprintln!("povo-ai keepalive: token refresh failed ({e})");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub fn start_test_server_with_mode(
    client: Arc<PovoClient>,
    mode: HarnessMode,
) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(AppState {
        client,
        session_path: None,
        api_key: None,
        mode,
        threads: Mutex::new(Vec::new()),
    });
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(stream) = incoming else { break };
            let st = Arc::clone(&state);
            std::thread::spawn(move || handle_connection(stream, st));
        }
    });
    addr
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(None);
    }
    let mut parts = request_line.trim_end_matches(['\r', '\n']).splitn(3, ' ');
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/").to_string();
    if method.is_empty() {
        return Ok(None);
    }

    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.trim_end_matches(['\r', '\n']).split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        target,
        headers,
        body,
    }))
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra_headers: &[(&str, &str)],
    payload: &Value,
) {
    let body = payload.to_string();
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn write_raw_json(stream: &mut TcpStream, status: u16, reason: &str, raw_json: &str) {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        raw_json.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(raw_json.as_bytes());
}

fn write_povo_error(stream: &mut TcpStream, err: PovoError) {
    let status = match &err {
        PovoError::Api { status, .. } => *status,
        PovoError::Unauthenticated => 401,
        PovoError::InvalidArgument(_) => 400,
        _ => 502,
    };
    let reason = if status == 401 {
        "Unauthorized"
    } else if status == 400 {
        "Bad Request"
    } else {
        "Bad Gateway"
    };
    write_json(
        stream,
        status,
        reason,
        &[],
        &json!({ "error": { "message": err.to_string() } }),
    );
}

fn start_sse(stream: &mut TcpStream) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nAccess-Control-Allow-Origin: *\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
    stream.write_all(head.as_bytes())?;
    stream.flush()
}

fn send_sse_chunk(stream: &mut TcpStream, data: &str) -> std::io::Result<()> {
    let line = format!("data: {data}\n\n");
    let frame = format!("{:x}\r\n{}\r\n", line.len(), line);
    stream.write_all(frame.as_bytes())?;
    stream.flush()
}

fn end_sse(stream: &mut TcpStream) {
    let _ = send_sse_chunk(stream, "[DONE]");
    let _ = stream.write_all(b"0\r\n\r\n");
    let _ = stream.flush();
}

struct SseWriter {
    stream: Arc<Mutex<TcpStream>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    keepalive_handle: Option<std::thread::JoinHandle<()>>,
}

impl SseWriter {
    fn start(mut stream: TcpStream, keepalive_interval: Duration) -> std::io::Result<Self> {
        start_sse(&mut stream)?;
        let stream = Arc::new(Mutex::new(stream));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let s_clone = Arc::clone(&stream);
        let st_clone = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let ping = ": keepalive\n\n";
            let frame = format!("{:x}\r\n{ping}\r\n", ping.len());
            let (lock, cvar) = &*st_clone;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*guard {
                let (g, res) = cvar
                    .wait_timeout(guard, keepalive_interval)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if *guard {
                    break;
                }
                if res.timed_out() {
                    if let Ok(mut sock) = s_clone.lock() {
                        if sock.write_all(frame.as_bytes()).is_err() || sock.flush().is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Self {
            stream,
            stop,
            keepalive_handle: Some(handle),
        })
    }

    fn send_data(&self, data: &str) {
        if let Ok(mut sock) = self.stream.lock() {
            let _ = send_sse_chunk(&mut sock, data);
        }
    }

    fn finish(mut self) {
        let (lock, cvar) = &*self.stop;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(h) = self.keepalive_handle.take() {
            let _ = h.join();
        }
        if let Ok(mut sock) = self.stream.lock() {
            end_sse(&mut sock);
        }
    }
}

fn flatten_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| match item {
                Value::Object(map)
                    if map.get("type").and_then(|v| v.as_str()) == Some("text") =>
                {
                    map.get("text").and_then(|v| v.as_str()).map(str::to_string)
                }
                Value::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn normalize_messages(messages: &[OpenAiMessage]) -> Vec<(String, String)> {
    messages
        .iter()
        .filter_map(|m| {
            let text = flatten_content(&m.content);
            let trimmed = text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some((m.role.clone(), trimmed.to_string()))
            }
        })
        .collect()
}

fn format_normalized_prompt(msgs: &[(String, String)], include_role_tags: bool) -> String {
    if msgs.is_empty() {
        return String::new();
    }
    if msgs.len() == 1 && (!include_role_tags || msgs[0].0 == "user") {
        return msgs[0].1.clone();
    }
    msgs.iter()
        .map(|(role, content)| {
            let tag = match role.as_str() {
                "system" => "[System]",
                "assistant" => "[Assistant]",
                _ => "[User]",
            };
            format!("{tag}\n{content}")
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn find_matching_thread_ctx(
    threads: &[ConversationThread],
    model: &str,
    incoming: &[(String, String)],
) -> Option<(String, usize)> {
    threads
        .iter()
        .filter(|t| {
            t.model == model
                && !t.transcript.is_empty()
                && t.transcript.len() < incoming.len()
                && incoming[..t.transcript.len()] == t.transcript[..]
        })
        .max_by_key(|t| (t.transcript.len(), t.last_used))
        .map(|t| (t.context_id.clone(), t.transcript.len()))
}

fn upsert_thread(
    threads: &mut Vec<ConversationThread>,
    model: String,
    mut incoming: Vec<(String, String)>,
    reply_text: String,
    context_id: String,
) {
    if context_id.trim().is_empty() || reply_text.trim().is_empty() {
        return;
    }
    incoming.push(("assistant".to_string(), reply_text.trim().to_string()));
    let now = epoch_secs();
    if let Some(existing) = threads.iter_mut().find(|t| t.context_id == context_id) {
        existing.model = model;
        existing.transcript = incoming;
        existing.last_used = now;
        return;
    }
    if threads.len() >= MAX_THREADS {
        if let Some((oldest_idx, _)) = threads
            .iter()
            .enumerate()
            .min_by_key(|(_, t)| t.last_used)
        {
            threads.remove(oldest_idx);
        }
    }
    threads.push(ConversationThread {
        model,
        transcript: incoming,
        context_id,
        last_used: now,
    });
}

fn usage_json_value(
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    total_tokens: Option<i64>,
) -> Option<Value> {
    if prompt_tokens.is_none() && completion_tokens.is_none() && total_tokens.is_none() {
        return None;
    }
    let p = prompt_tokens.unwrap_or(0);
    let c = completion_tokens.unwrap_or(0);
    let t = total_tokens.unwrap_or(p + c);
    Some(json!({
        "prompt_tokens": p,
        "completion_tokens": c,
        "total_tokens": t,
    }))
}

fn messages_to_prompt(messages: &[OpenAiMessage], has_context: bool) -> String {
    if messages.is_empty() {
        return String::new();
    }
    if has_context {
        if let Some(m) = messages.iter().rev().find(|m| m.role == "user") {
            return flatten_content(&m.content);
        }
        return flatten_content(&messages[messages.len() - 1].content);
    }
    let norm = normalize_messages(messages);
    format_normalized_prompt(&norm, norm.len() > 1)
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn resolve_client(req: &HttpRequest, state: &AppState) -> Arc<PovoClient> {
    if let Some(tok) = req
        .headers
        .get("x-povo-auth")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return state.client.clone_for_token(tok.to_string());
    }
    if state.api_key.is_none() {
        if let Some(auth) = req.headers.get("authorization") {
            if let Some(tok) = auth
                .strip_prefix("Bearer ")
                .or_else(|| auth.strip_prefix("bearer "))
                .map(str::trim)
            {
                if !tok.is_empty() && !matches!(tok, "povo" | "dummy" | "sk-povo") {
                    return state.client.clone_for_token(tok.to_string());
                }
            }
        }
    }
    Arc::clone(&state.client)
}

fn authorized(req: &HttpRequest, state: &AppState) -> bool {
    let Some(expected) = &state.api_key else {
        return true;
    };
    if req.headers.get("x-api-key").map(String::as_str) == Some(expected.as_str()) {
        return true;
    }
    if let Some(auth) = req.headers.get("authorization") {
        if let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            return bearer.trim() == expected.as_str();
        }
    }
    false
}

fn handle_connection(mut stream: TcpStream, state: Arc<AppState>) {
    let Ok(Some(req)) = read_request(&mut stream) else {
        return;
    };
    if req.method == "OPTIONS" {
        let _ = stream.write_all(
            b"HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Headers: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nConnection: close\r\n\r\n",
        );
        return;
    }

    let (path, query) = req
        .target
        .split_once('?')
        .unwrap_or((req.target.as_str(), ""));

    if req.method == "GET" && path == "/povo-ai/health" {
        write_json(
            &mut stream,
            200,
            "OK",
            &[],
            &json!({
                "status": "ok",
                "has_token": state.client.auth_token().is_some(),
                "has_ai_session": state.client.ai_refresh_cookie().is_some(),
                "token_expires_at": state.client.expires_at(),
            }),
        );
        return;
    }

    if !authorized(&req, &state) {
        write_json(
            &mut stream,
            401,
            "Unauthorized",
            &[],
            &json!({ "error": { "message": "Invalid API key" } }),
        );
        return;
    }

    let client = resolve_client(&req, &state);
    dispatch_authed(&req, path, query, stream, &state, &client);
    if Arc::ptr_eq(&client, &state.client) {
        if let Some(ref p) = state.session_path {
            persist_client_session(p, &state.client);
        }
    }
}

fn dispatch_authed(
    req: &HttpRequest,
    path: &str,
    query: &str,
    mut stream: TcpStream,
    state: &Arc<AppState>,
    client: &Arc<PovoClient>,
) {

    match (req.method.as_str(), path) {
        ("GET", "/v1/models") => match client.ai_landing_json(false) {
            Ok(raw) => {
                let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let models = parsed
                    .get("supported_ai_models")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let data: Vec<Value> = models
                    .into_iter()
                    .filter_map(|m| match &m {
                        Value::Object(obj) => obj
                            .get("model_id")
                            .or_else(|| obj.get("id"))
                            .or_else(|| obj.get("name"))
                            .and_then(|v| v.as_str())
                            .map(|id| {
                                json!({
                                    "id": id,
                                    "object": "model",
                                    "created": 0,
                                    "owned_by": "povo-ai",
                                    "metadata": m,
                                })
                            }),
                        Value::String(id) if !id.is_empty() => Some(json!({
                            "id": id,
                            "object": "model",
                            "created": 0,
                            "owned_by": "povo-ai",
                        })),
                        _ => None,
                    })
                    .collect();
                write_json(&mut stream, 200, "OK", &[], &json!({ "object": "list", "data": data }));
            }
            Err(e) => write_povo_error(&mut stream, e),
        },

        ("POST", "/v1/chat/completions") => {
            let parsed: OpenAiChatRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &[],
                        &json!({ "error": { "message": e.to_string() } }),
                    );
                    return;
                }
            };
            let model_label = if parsed.model.is_empty() {
                "povo-ai".to_string()
            } else {
                parsed.model.clone()
            };
            let include_usage = parsed
                .stream_options
                .as_ref()
                .is_some_and(|o| o.include_usage);
            let incoming_norm = normalize_messages(&parsed.messages);

            let (prompt, resolved_ctx, ephemeral, track_auto) = if !parsed.context_id.is_empty() {
                (
                    messages_to_prompt(&parsed.messages, true),
                    Some(parsed.context_id.clone()),
                    false,
                    true,
                )
            } else {
                let use_ephemeral =
                    parsed.ephemeral.unwrap_or(state.mode == HarnessMode::Stateless);
                if use_ephemeral {
                    (
                        messages_to_prompt(&parsed.messages, false),
                        None,
                        true,
                        false,
                    )
                } else {
                    let matched = state
                        .threads
                        .lock()
                        .ok()
                        .and_then(|t| find_matching_thread_ctx(&t, &model_label, &incoming_norm));
                    if let Some((ctx, prefix_len)) = matched {
                        let tail = &incoming_norm[prefix_len..];
                        (
                            format_normalized_prompt(tail, tail.len() > 1),
                            Some(ctx),
                            false,
                            true,
                        )
                    } else {
                        (
                            format_normalized_prompt(&incoming_norm, incoming_norm.len() > 1),
                            None,
                            false,
                            true,
                        )
                    }
                }
            };

            if prompt.trim().is_empty() {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": { "message": "messages must contain non-empty text" } }),
                );
                return;
            }
            let ai_req = PovoAiChatRequest {
                prompt,
                model: (!parsed.model.is_empty()).then_some(parsed.model),
                context_id: resolved_ctx.clone(),
                feature_id: (!parsed.feature_id.is_empty()).then_some(parsed.feature_id),
                search_web: parsed.search_web,
                deep_research: parsed.deep_research,
                conversation_type: None,
                request_type: None,
                ephemeral,
            };
            let cmpl_id = format!("chatcmpl-{:x}", epoch_secs());
            let created = epoch_secs();

            if !parsed.stream {
                match client.ai_chat(ai_req) {
                    Ok(res) => {
                        let final_ctx = res
                            .context_id
                            .clone()
                            .filter(|s| !s.is_empty())
                            .or_else(|| resolved_ctx.clone());
                        if track_auto {
                            if let Some(ref cid) = final_ctx {
                                if let Ok(mut guard) = state.threads.lock() {
                                    upsert_thread(
                                        &mut guard,
                                        model_label.clone(),
                                        incoming_norm,
                                        res.text.clone(),
                                        cid.clone(),
                                    );
                                }
                            }
                        }
                        let ctx_hdr = final_ctx.clone().unwrap_or_default();
                        let hdrs: Vec<(&str, &str)> = if ctx_hdr.is_empty() {
                            vec![]
                        } else {
                            vec![("X-Povo-Context-Id", ctx_hdr.as_str())]
                        };
                        let mut resp_json = json!({
                            "id": cmpl_id,
                            "object": "chat.completion",
                            "created": created,
                            "model": model_label,
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": res.text },
                                "finish_reason": "stop",
                            }],
                            "povo": {
                                "context_id": final_ctx,
                                "message_id": res.message_id,
                                "image_url": res.image_url,
                                "request_id": res.request_id,
                            },
                        });
                        if let Some(u) = usage_json_value(
                            res.prompt_tokens,
                            res.completion_tokens,
                            res.total_tokens,
                        ) {
                            resp_json["usage"] = u;
                        }
                        write_json(&mut stream, 200, "OK", &hdrs, &resp_json);
                    }
                    Err(e) => write_povo_error(&mut stream, e),
                }
                return;
            }

            let Ok(sse) = SseWriter::start(stream, Duration::from_secs(15)) else {
                return;
            };
            let mut role_sent = false;
            let mut sent_stop = false;
            let res = client.ai_chat_stream(ai_req, |chunk| {
                if !chunk.delta.is_empty() {
                    let delta = if !role_sent {
                        role_sent = true;
                        json!({ "role": "assistant", "content": chunk.delta })
                    } else {
                        json!({ "content": chunk.delta })
                    };
                    let payload = json!({
                        "id": cmpl_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_label,
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }],
                    });
                    sse.send_data(&payload.to_string());
                }
                if chunk.done {
                    sent_stop = true;
                    let mut end_payload = json!({
                        "id": cmpl_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_label,
                        "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                        "povo": {
                            "context_id": chunk.context_id.clone().or_else(|| resolved_ctx.clone()),
                            "message_id": chunk.message_id
                        },
                    });
                    if include_usage {
                        if let Some(u) = usage_json_value(
                            chunk.prompt_tokens,
                            chunk.completion_tokens,
                            chunk.total_tokens,
                        ) {
                            end_payload["usage"] = u;
                        }
                    }
                    sse.send_data(&end_payload.to_string());
                }
            });
            match res {
                Ok(comp) => {
                    let final_ctx = comp
                        .context_id
                        .clone()
                        .filter(|s| !s.is_empty())
                        .or_else(|| resolved_ctx.clone());
                    if track_auto {
                        if let Some(ref cid) = final_ctx {
                            if let Ok(mut guard) = state.threads.lock() {
                                upsert_thread(
                                    &mut guard,
                                    model_label.clone(),
                                    incoming_norm,
                                    comp.text.clone(),
                                    cid.clone(),
                                );
                            }
                        }
                    }
                    if !sent_stop {
                        let mut end_payload = json!({
                            "id": cmpl_id,
                            "object": "chat.completion.chunk",
                            "created": created,
                            "model": model_label,
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                            "povo": { "context_id": final_ctx, "message_id": comp.message_id },
                        });
                        if include_usage {
                            if let Some(u) = usage_json_value(
                                comp.prompt_tokens,
                                comp.completion_tokens,
                                comp.total_tokens,
                            ) {
                                end_payload["usage"] = u;
                            }
                        }
                        sse.send_data(&end_payload.to_string());
                    }
                }
                Err(e) => {
                    sse.send_data(&json!({ "error": e.to_string() }).to_string());
                }
            }
            sse.finish();
        }

        ("GET", "/povo-ai/landing") => {
            let refresh = query.contains("refresh_session=true");
            match client.ai_landing_json(refresh) {
                Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                Err(e) => write_povo_error(&mut stream, e),
            }
        }

        ("POST", "/povo-ai/eligibility") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}));
            let bal = body.get("available_balance").and_then(|v| v.as_i64());
            let st = body.get("user_status").and_then(|v| v.as_i64());
            match client.ai_eligibility_json(bal, st) {
                Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                Err(e) => write_povo_error(&mut stream, e),
            }
        }

        ("POST", "/povo-ai/accept-terms") => {
            let version = query
                .split('&')
                .find_map(|p| p.strip_prefix("version="))
                .unwrap_or("1");
            match client.ai_accept_terms_json(version.to_string()) {
                Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                Err(e) => write_povo_error(&mut stream, e),
            }
        }

        ("GET", "/povo-ai/features") => match client.ai_active_features_json() {
            Ok(raw) => write_raw_json(&mut stream, 200, "OK", &format!(r#"{{"features":{raw}}}"#)),
            Err(e) => write_povo_error(&mut stream, e),
        },

        ("GET", "/povo-ai/history") => match client.ai_history_preview_json() {
            Ok(raw) => write_raw_json(
                &mut stream,
                200,
                "OK",
                &format!(r#"{{"conversations":{raw}}}"#),
            ),
            Err(e) => write_povo_error(&mut stream, e),
        },

        ("GET", "/povo-ai/images") => match client.ai_user_generated_images_json() {
            Ok(raw) => write_raw_json(&mut stream, 200, "OK", &format!(r#"{{"images":{raw}}}"#)),
            Err(e) => write_povo_error(&mut stream, e),
        },

        ("POST", "/povo-ai/chat") => {
            let parsed: NativeChatRequest = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &[],
                        &json!({ "error": { "message": e.to_string() } }),
                    );
                    return;
                }
            };
            let ai_req = PovoAiChatRequest {
                prompt: parsed.prompt,
                model: (!parsed.model.is_empty()).then_some(parsed.model),
                context_id: (!parsed.context_id.is_empty()).then_some(parsed.context_id),
                feature_id: (!parsed.feature_id.is_empty()).then_some(parsed.feature_id),
                search_web: parsed.search_web,
                deep_research: parsed.deep_research,
                conversation_type: (!parsed.conversation_type.is_empty())
                    .then_some(parsed.conversation_type),
                request_type: (!parsed.request_type.is_empty()).then_some(parsed.request_type),
                ephemeral: parsed.ephemeral,
            };
            if !parsed.stream {
                match client.ai_chat(ai_req) {
                    Ok(res) => write_json(
                        &mut stream,
                        200,
                        "OK",
                        &[],
                        &json!({
                            "text": res.text,
                            "context_id": res.context_id,
                            "message_id": res.message_id,
                            "status_code": res.status_code,
                            "status_message": res.status_message,
                            "image_url": res.image_url,
                            "request_id": res.request_id,
                            "usage": usage_json_value(
                                res.prompt_tokens,
                                res.completion_tokens,
                                res.total_tokens,
                            ),
                        }),
                    ),
                    Err(e) => write_povo_error(&mut stream, e),
                }
                return;
            }
            let Ok(sse) = SseWriter::start(stream, Duration::from_secs(15)) else {
                return;
            };
            if let Err(e) = client.ai_chat_stream(ai_req, |chunk| {
                let payload = json!({
                    "delta": chunk.delta,
                    "text": chunk.text,
                    "done": chunk.done,
                    "context_id": chunk.context_id,
                    "message_id": chunk.message_id,
                    "image_url": chunk.image_url,
                });
                sse.send_data(&payload.to_string());
            }) {
                sse.send_data(&json!({ "error": e.to_string() }).to_string());
            }
            sse.finish();
        }

        ("POST", "/povo-ai/tts") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &[],
                        &json!({ "error": { "message": e.to_string() } }),
                    );
                    return;
                }
            };
            let ctx = body.get("context_id").and_then(|v| v.as_str()).unwrap_or("");
            let msg = body.get("message_id").and_then(|v| v.as_str()).unwrap_or("");
            let txt = body.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let voice = body.get("voice").and_then(|v| v.as_str()).map(str::to_string);
            let model = body.get("model").and_then(|v| v.as_str()).map(str::to_string);
            match client.ai_tts_json(ctx.to_string(), msg.to_string(), txt.to_string(), voice, model) {
                Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                Err(e) => write_povo_error(&mut stream, e),
            }
        }

        ("POST", "/povo-ai/auth/token") => {
            let body: Value = match serde_json::from_slice(&req.body) {
                Ok(v) => v,
                Err(e) => {
                    write_json(
                        &mut stream,
                        400,
                        "Bad Request",
                        &[],
                        &json!({ "error": { "message": e.to_string() } }),
                    );
                    return;
                }
            };
            let Some(tok) = body.get("auth_token").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                write_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &[],
                    &json!({ "error": { "message": "auth_token is required" } }),
                );
                return;
            };
            state.client.set_auth_token(tok.to_string());
            state.client.set_ai_cookies(None, None, None);
            let _ = state.client.ai_landing_json(true);
            if let Some(p) = &state.session_path {
                persist_client_session(p, &state.client);
            }
            write_json(
                &mut stream,
                200,
                "OK",
                &[],
                &json!({
                    "ok": true,
                    "has_ai_session": state.client.ai_refresh_cookie().is_some(),
                }),
            );
        }

        _ if path.starts_with("/povo-ai/conversations/") => {
            let rest = &path["/povo-ai/conversations/".len()..];
            if req.method == "GET" && !rest.contains('/') {
                match client.ai_context_fetch_json(rest.to_string()) {
                    Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                    Err(e) => write_povo_error(&mut stream, e),
                }
            } else if req.method == "DELETE" && !rest.contains('/') {
                match client.ai_delete_conversation_json(rest.to_string()) {
                    Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                    Err(e) => write_povo_error(&mut stream, e),
                }
            } else if req.method == "POST" && rest.ends_with("/rename") {
                let ctx = &rest[..rest.len() - "/rename".len()];
                let title = serde_json::from_slice::<Value>(&req.body)
                    .ok()
                    .and_then(|v| v.get("title").and_then(|t| t.as_str()).map(str::to_string))
                    .unwrap_or_default();
                match client.ai_rename_conversation_json(ctx.to_string(), title) {
                    Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                    Err(e) => write_povo_error(&mut stream, e),
                }
            } else if req.method == "POST" && rest.ends_with("/pin") {
                let ctx = &rest[..rest.len() - "/pin".len()];
                let pinned = serde_json::from_slice::<Value>(&req.body)
                    .ok()
                    .and_then(|v| v.get("is_pinned").and_then(|b| b.as_bool()))
                    .unwrap_or(true);
                match client.ai_pin_conversation_json(ctx.to_string(), pinned) {
                    Ok(raw) => write_raw_json(&mut stream, 200, "OK", &raw),
                    Err(e) => write_povo_error(&mut stream, e),
                }
            } else {
                write_json(
                    &mut stream,
                    404,
                    "Not Found",
                    &[],
                    &json!({ "error": { "message": "not found" } }),
                );
            }
        }

        _ => write_json(
            &mut stream,
            404,
            "Not Found",
            &[],
            &json!({ "error": { "message": "not found" } }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http_call(addr: std::net::SocketAddr, method: &str, path: &str, body: Option<&str>) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        let raw = if let Some(b) = body {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            )
        } else {
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
        };
        s.write_all(raw.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn openai_and_native_routes_work_end_to_end() {
        let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
        let up_addr = upstream.local_addr().unwrap();
        let captured_reqs: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured_reqs);

        std::thread::spawn(move || loop {
            let Ok((mut s, _)) = upstream.accept() else { break };
            let mut raw = Vec::new();
            let mut buf = [0_u8; 4096];
            let mut header_end = None;
            let mut content_len = 0_usize;
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none() {
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let hdrs = String::from_utf8_lossy(&raw[..pos]);
                        for line in hdrs.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if raw.len() >= end + content_len {
                        break;
                    }
                }
            }
            let req = String::from_utf8_lossy(&raw).to_string();
            captured_clone.lock().unwrap().push(req.clone());
            if req.contains("/chatbox/landing") {
                let body = r#"{"data":{"supported_ai_models":[{"model_id":"gpt-4o","is_default":true}]}}"#;
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if req.contains("/chatbot/completions") {
                let c1 = r#"{"data":{"content":"Hello ","response":{"context_id":"ctx-42"}}}"#;
                let c2 = r#"{"data":{"content":"Hello Rust","response":{"context_id":"ctx-42","message_id":"msg-42"},"usage_breakdown":[{"call_type":"completion","model":"gpt-4o","input_token":21,"output_token":7,"total_token":28}],"status":{"code":200,"message":"Request completed"}}}"#;
                let body = format!("{c1}{c2}");
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            } else if req.contains("/chatbox/history-preview") {
                let body = r#"{"data":[{"_id":"ctx-42","title":"Rust chat"}]}"#;
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            }
            let _ = s.flush();
        });

        let c = PovoClient::new("dev-test".to_string(), "1.72.0-JP".to_string());
        c.set_auth_token("jwt-test".to_string());
        c.set_ai_auto_refresh(false);
        c.ai_set_base_url(
            format!("http://{up_addr}/v1/povo/aistore"),
            "https://aistore.circles.life".to_string(),
        );
        let srv_addr = start_test_server_with_mode(Arc::clone(&c), HarnessMode::Auto);

        let health = http_call(srv_addr, "GET", "/povo-ai/health", None);
        assert!(health.contains(r#""has_token":true"#), "{health}");

        let models = http_call(srv_addr, "GET", "/v1/models", None);
        assert!(models.contains(r#""id":"gpt-4o""#), "{models}");

        // Turn 1 (Auto): should omit "files" and record ctx-42 + usage
        let comp = http_call(
            srv_addr,
            "POST",
            "/v1/chat/completions",
            Some(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#),
        );
        assert!(comp.contains("X-Povo-Context-Id: ctx-42"), "{comp}");
        assert!(comp.contains(r#""content":"Hello Rust""#), "{comp}");
        assert!(comp.contains(r#""prompt_tokens":21"#), "{comp}");
        assert!(comp.contains(r#""total_tokens":28"#), "{comp}");

        // Turn 2 (Auto prefix match): should automatically reuse ctx-42 and send only "follow up"
        let comp2 = http_call(
            srv_addr,
            "POST",
            "/v1/chat/completions",
            Some(
                r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"},{"role":"assistant","content":"Hello Rust"},{"role":"user","content":"follow up"}]}"#,
            ),
        );
        assert!(comp2.contains("X-Povo-Context-Id: ctx-42"), "{comp2}");

        // Turn 3 (Unrelated topic): should start fresh with context_id: ""
        let _comp3 = http_call(
            srv_addr,
            "POST",
            "/v1/chat/completions",
            Some(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"new topic"}]}"#),
        );

        // Turn 4 (SSE streaming + stream_options.include_usage)
        let sse = http_call(
            srv_addr,
            "POST",
            "/v1/chat/completions",
            Some(
                r#"{"model":"gpt-4o","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"stream hi"}]}"#,
            ),
        );
        assert!(sse.contains("text/event-stream"), "{sse}");
        assert!(sse.contains(r#""content":"Hello ""#), "{sse}");
        assert!(sse.contains(r#""content":"Rust""#), "{sse}");
        assert!(sse.contains(r#""total_tokens":28"#), "{sse}");
        assert!(sse.contains("data: [DONE]"), "{sse}");

        // Turn 5 (Stateless server mode): should include "files":[] and context_id:""
        let stateless_addr = start_test_server_with_mode(c, HarnessMode::Stateless);
        let comp_stateless = http_call(
            stateless_addr,
            "POST",
            "/v1/chat/completions",
            Some(
                r#"{"model":"gpt-4o","messages":[{"role":"user","content":"first"},{"role":"assistant","content":"ok"},{"role":"user","content":"second"}]}"#,
            ),
        );
        assert!(comp_stateless.contains(r#""content":"Hello Rust""#), "{comp_stateless}");

        let hist = http_call(srv_addr, "GET", "/povo-ai/history", None);
        assert!(hist.contains("Rust chat"), "{hist}");

        let up_reqs = captured_reqs.lock().unwrap();
        let chat_reqs: Vec<&String> = up_reqs
            .iter()
            .filter(|r| r.contains("/chatbot/completions"))
            .collect();
        assert_eq!(chat_reqs.len(), 5, "expected 5 upstream chat calls");
        // Call 0: turn 1 -> no files, empty context_id
        assert!(!chat_reqs[0].contains(r#""files""#), "{}", chat_reqs[0]);
        assert!(chat_reqs[0].contains(r#""context_id":"""#), "{}", chat_reqs[0]);
        // Call 1: turn 2 -> matched ctx-42, sends only "follow up"
        assert!(chat_reqs[1].contains(r#""context_id":"ctx-42""#), "{}", chat_reqs[1]);
        assert!(chat_reqs[1].contains(r#""user_prompt":"follow up""#), "{}", chat_reqs[1]);
        // Call 2: unrelated -> fresh empty context_id
        assert!(chat_reqs[2].contains(r#""context_id":"""#), "{}", chat_reqs[2]);
        assert!(chat_reqs[2].contains(r#""user_prompt":"new topic""#), "{}", chat_reqs[2]);
        // Call 4: stateless -> includes "files":[], empty context_id, flattened prompt
        assert!(chat_reqs[4].contains(r#""files":[]"#), "{}", chat_reqs[4]);
        assert!(chat_reqs[4].contains(r#""context_id":"""#), "{}", chat_reqs[4]);
        assert!(chat_reqs[4].contains("second"), "{}", chat_reqs[4]);
    }

    #[test]
    fn sse_writer_emits_keepalive_and_done() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_sock = TcpStream::connect(addr).unwrap();
        let (server_sock, _) = listener.accept().unwrap();

        let sse = SseWriter::start(server_sock, Duration::from_millis(20)).unwrap();
        std::thread::sleep(Duration::from_millis(75));
        sse.send_data(r#"{"ok":true}"#);
        sse.finish();

        let mut raw = String::new();
        let mut reader = client_sock;
        reader.read_to_string(&mut raw).unwrap();
        assert!(raw.contains(": keepalive\n\n"), "{raw}");
        assert!(raw.contains(r#"data: {"ok":true}"#), "{raw}");
        assert!(raw.contains("data: [DONE]\n\n"), "{raw}");
        assert!(raw.ends_with("\r\n0\r\n\r\n"), "{raw}");
    }
}

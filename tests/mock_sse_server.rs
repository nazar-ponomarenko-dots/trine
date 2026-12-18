use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use trine::core::context::BudgetProfile;
use trine::core::events::{AgentEvent, EventSink};
use trine::core::transcript::JsonlTranscript;
use trine::core::types::{ContentBlock, Message, ProviderErrorKind, Role, StopReason};
use trine::modes::hybrid::{HybridConfig, run_hybrid_loop};
use trine::modes::loop_basic::{BasicLoopConfig, run_basic_loop};
use trine::modes::outcome::RunOutcome;
use trine::modes::stateless::{StatelessConfig, run_stateless_loop};
use trine::oracle::{BridgeFormat, OracleClient};
use trine::providers::gemini::{GeminiConfig, GeminiProvider};
use trine::providers::openai::OpenAiProvider;
use trine::providers::{
    AnthropicProvider, FallbackPool, LlmProvider, ProviderRequest, StreamEvent,
};
use trine::tools::dispatcher::ToolRegistry;

struct MockResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    chunk_size: Option<usize>,
    cut_after: Option<usize>,
}

impl MockResponse {
    fn sse(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            chunk_size: None,
            cut_after: None,
        }
    }

    fn broken_sse(body: impl Into<Vec<u8>>, cut_after: usize) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            chunk_size: None,
            cut_after: Some(cut_after),
        }
    }

    fn chunked_sse(body: impl Into<Vec<u8>>, chunk_size: usize) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            chunk_size: Some(chunk_size),
            cut_after: None,
        }
    }

    fn error(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
            chunk_size: None,
            cut_after: None,
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

async fn spawn_server<F>(handler: F) -> (SocketAddr, Arc<AtomicUsize>)
where
    F: Fn(usize, Value) -> MockResponse + Send + Sync + 'static,
{
    let (addr, requests, _) = spawn_server_with_capture(handler).await;
    (addr, requests)
}

async fn spawn_server_with_capture<F>(
    handler: F,
) -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<(usize, String, Value)>>>,
)
where
    F: Fn(usize, Value) -> MockResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let requests = Arc::new(AtomicUsize::new(0));
    let journal = Arc::new(Mutex::new(Vec::new()));
    let counter = requests.clone();
    let log = journal.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            let counter = counter.clone();
            let log = log.clone();
            tokio::spawn(async move {
                let Some((head, body)) = read_http_request(&mut socket).await else {
                    return;
                };
                let turn = counter.fetch_add(1, Ordering::SeqCst) + 1;
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let request = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
                log.lock().unwrap().push((turn, path, request.clone()));
                write_response(&mut socket, handler(turn, request)).await;
            });
        }
    });
    (addr, requests, journal)
}

async fn read_http_request(socket: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some((head, buf[body_start..].to_vec()))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn write_response(socket: &mut TcpStream, response: MockResponse) {
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        reason,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    if socket.write_all(head.as_bytes()).await.is_err() {
        return;
    }
    if let Some(cut) = response.cut_after {
        let end = cut.min(response.body.len());
        let _ = socket.write_all(&response.body[..end]).await;
        let _ = socket.flush().await;
        let _ = socket.shutdown().await;
        return;
    }
    match response.chunk_size {
        Some(size) => {
            for chunk in response.body.chunks(size.max(1)) {
                if socket.write_all(chunk).await.is_err() {
                    return;
                }
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        None => {
            let _ = socket.write_all(&response.body).await;
        }
    }
    let _ = socket.flush().await;
    let _ = socket.shutdown().await;
}

fn sse(payload: &Value) -> String {
    format!("data: {payload}\r\n\r\n")
}

fn user(text: &str) -> Message {
    Message {
        role: Role::User,
        content: vec![ContentBlock::Text {
            text: text.to_string(),
        }],
        tool_calls: None,
    }
}

fn text_body(text: &str) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {"content": text}}]
    })));
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 9, "completion_tokens": 3}
    })));
    body.push_str("data: [DONE]\r\n\r\n");
    body.into_bytes()
}

fn tool_call_body(id: &str, name: &str, arguments: &Value) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(&sse(&json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }]
            }
        }]
    })));
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 5}
    })));
    body.push_str("data: [DONE]\r\n\r\n");
    body.into_bytes()
}

fn parallel_tool_call_body_with_signature(signature: &str) -> Vec<u8> {
    let mut body = String::new();
    body.push_str(&sse(&json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [
                    {
                        "index": 0,
                        "id": "call_signed",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"},
                        "extra_content": {"google": {"thought_signature": signature}}
                    },
                    {
                        "index": 1,
                        "id": "call_plain",
                        "type": "function",
                        "function": {"name": "read", "arguments": "{\"path\":\"b.txt\"}"}
                    }
                ]
            }
        }]
    })));
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 20, "completion_tokens": 8}
    })));
    body.push_str("data: [DONE]\r\n\r\n");
    body.into_bytes()
}

async fn collect_events(provider: &OpenAiProvider, request: ProviderRequest) -> Vec<StreamEvent> {
    let mut stream = provider.stream(request).await.expect("stream starts");
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let terminal = matches!(event, StreamEvent::Done { .. } | StreamEvent::Error(_));
        events.push(event);
        if terminal {
            break;
        }
    }
    events
}

fn joined_text(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn done_message(events: Vec<StreamEvent>) -> (StopReason, Message) {
    events
        .into_iter()
        .find_map(|event| match event {
            StreamEvent::Done {
                stop_reason,
                message,
            } => Some((stop_reason, message)),
            _ => None,
        })
        .expect("terminal Done event")
}

#[tokio::test]
async fn test_sse_chunked_utf8_and_crlf() {
    let mut body = String::new();
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {"content": "Привет, "}}]
    })));
    body.push_str(": keepalive\r\n\r\n");
    body.push_str(
        "data: {\"choices\":[{\"index\":0,\"delta\":\r\ndata: {\"content\":\"мир! 🚀\"}}]}\r\n\r\n",
    );
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 2,
            "prompt_tokens_details": {"cached_tokens": 4}
        }
    })));
    body.push_str("data: [DONE]\r\n\r\n");

    let (addr, _) = spawn_server(move |_, _| MockResponse::chunked_sse(body.clone(), 3)).await;
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), None);
    let events = collect_events(
        &provider,
        ProviderRequest::new("mock-model", "", vec![user("say hi")]),
    )
    .await;

    assert_eq!(joined_text(&events), "Привет, мир! 🚀");
    let usage = events
        .iter()
        .find_map(|event| match event {
            StreamEvent::Usage(usage) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage.input_tokens, 10);
    assert_eq!(usage.cached_input_tokens, 4);
    assert_eq!(usage.output_tokens, 2);
    let (stop_reason, _) = done_message(events);
    assert_eq!(stop_reason, StopReason::EndTurn);
}

#[tokio::test]
async fn test_fragmented_tool_call_with_stop_finish_reason() {
    let raw_arguments = r#"{"path":"src/main.rs"}"#;
    let mut body = String::new();
    body.push_str(&sse(&json!({
        "choices": [{
            "index": 0,
            "delta": {
                "tool_calls": [{
                    "index": 0,
                    "id": "call_abc",
                    "type": "function",
                    "function": {"name": "read", "arguments": ""}
                }]
            }
        }]
    })));
    let chars: Vec<char> = raw_arguments.chars().collect();
    for chunk in chars.chunks(2) {
        let fragment: String = chunk.iter().collect();
        body.push_str(&sse(&json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{"index": 0, "function": {"arguments": fragment}}]}
            }]
        })));
    }
    body.push_str(&sse(&json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
    })));
    body.push_str("data: [DONE]\r\n\r\n");

    let (addr, _) = spawn_server(move |_, _| MockResponse::sse(body.clone())).await;
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), None);
    let events = collect_events(
        &provider,
        ProviderRequest::new("mock-model", "", vec![user("read main")]),
    )
    .await;

    let (stop_reason, message) = done_message(events);
    assert_eq!(stop_reason, StopReason::ToolCalls);
    let calls = message.tool_calls.expect("tool calls are present");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_abc");
    assert_eq!(calls[0].name, "read");
    assert_eq!(calls[0].arguments, json!({"path": "src/main.rs"}));
}

#[tokio::test]
async fn test_thought_signature_roundtrip_via_extra_content() {
    let signature = "sig-google-abc123==";
    let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let capture = captured.clone();

    let (addr, _) = spawn_server(move |turn, request| match turn {
        1 => MockResponse::sse(parallel_tool_call_body_with_signature(signature)),
        2 => {
            *capture.lock().unwrap() = Some(request);
            MockResponse::sse(text_body("done"))
        }
        other => panic!("unexpected model turn {other}"),
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1beta/openai"), None);
    let history = vec![user("read both files")];
    let events = collect_events(
        &provider,
        ProviderRequest::new("gemini-3", "", history.clone()),
    )
    .await;

    let (stop_reason, assistant) = done_message(events);
    assert_eq!(stop_reason, StopReason::ToolCalls);
    let calls = assistant
        .tool_calls
        .clone()
        .expect("tool calls are present");
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].thought_signature.as_deref(), Some(signature));
    assert_eq!(calls[1].thought_signature, None);
    let block_signatures: Vec<_> = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall {
                thought_signature, ..
            } => Some(thought_signature.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(block_signatures, vec![Some(signature.to_string()), None]);

    let tool_results = Message {
        role: Role::Tool,
        content: calls
            .iter()
            .map(|call| ContentBlock::ToolResult {
                tool_call_id: call.id.clone(),
                name: call.name.clone(),
                content: "ok".into(),
                is_error: false,
            })
            .collect(),
        tool_calls: None,
    };
    collect_events(
        &provider,
        ProviderRequest::new(
            "gemini-3",
            "",
            vec![user("read both files"), assistant, tool_results],
        ),
    )
    .await;

    let sent = captured
        .lock()
        .unwrap()
        .clone()
        .expect("second turn captured");
    let assistant_out = sent["messages"]
        .as_array()
        .expect("messages array")
        .iter()
        .find(|message| message["role"] == json!("assistant"))
        .expect("assistant turn is echoed back");
    let tool_calls = assistant_out["tool_calls"].as_array().expect("tool_calls");
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(
        tool_calls[0]["extra_content"]["google"]["thought_signature"],
        json!(signature)
    );
    assert!(
        tool_calls[1].get("extra_content").is_none(),
        "подпись не должна размножаться на вызовы без неё"
    );
}

#[tokio::test]
async fn test_error_429_classification() {
    let (addr, _) = spawn_server(|_, _| {
        MockResponse::error(
            429,
            r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
        )
        .with_header("retry-after", "1")
    })
    .await;
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), None);
    let error = provider
        .stream(ProviderRequest::new("m", "", vec![user("hi")]))
        .await
        .err()
        .expect("429 is an error");
    assert_eq!(error.kind, ProviderErrorKind::RateLimited);
    assert_eq!(error.retry_after, Some(Duration::from_secs(1)));

    let (addr, _) = spawn_server(|_, _| {
        MockResponse::error(
            429,
            r#"{"error":{"code":"insufficient_quota","message":"out of credits"}}"#,
        )
    })
    .await;
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), None);
    let error = provider
        .stream(ProviderRequest::new("m", "", vec![user("hi")]))
        .await
        .err()
        .expect("quota is an error");
    assert_eq!(error.kind, ProviderErrorKind::QuotaExhausted);

    let (addr, _) = spawn_server(|_, _| MockResponse::error(402, "")).await;
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), None);
    let error = provider
        .stream(ProviderRequest::new("m", "", vec![user("hi")]))
        .await
        .err()
        .expect("402 is an error");
    assert_eq!(error.kind, ProviderErrorKind::QuotaExhausted);
}

#[derive(Default)]
struct RecordingSink {
    names: Mutex<Vec<String>>,
    text: Mutex<String>,
    tools: Mutex<Vec<String>>,
    last_usage: Mutex<Option<(u64, u64)>>,
}

impl EventSink for RecordingSink {
    fn emit(&self, event: AgentEvent) {
        if let AgentEvent::UsageUpdated {
            uncached_in,
            output,
            ..
        } = &event
        {
            *self.last_usage.lock().unwrap() = Some((*uncached_in, *output));
        }
        let name = match &event {
            AgentEvent::SessionStarted { .. } => "SessionStarted",
            AgentEvent::TextDelta(_) => "TextDelta",
            AgentEvent::ThinkingDelta(_) => "ThinkingDelta",
            AgentEvent::ToolStarted { .. } => "ToolStarted",
            AgentEvent::ToolFinished { .. } => "ToolFinished",
            AgentEvent::ProviderSwitched { .. } => "ProviderSwitched",
            AgentEvent::UsageUpdated { .. } => "UsageUpdated",
            AgentEvent::ApprovalRequired { .. } => "ApprovalRequired",
            AgentEvent::StepError { .. } => "StepError",
            AgentEvent::LedgerUpdated(_) => "LedgerUpdated",
            AgentEvent::FileChanged { .. } => "FileChanged",
            AgentEvent::TodosUpdated { .. } => "TodosUpdated",
            AgentEvent::EpochCompacted { .. } => "EpochCompacted",
            AgentEvent::StepCompleted => "StepCompleted",
            AgentEvent::ContextStats(_) => "ContextStats",
            AgentEvent::TurnFinished => "TurnFinished",
        };
        self.names.lock().unwrap().push(name.to_string());
        if let AgentEvent::ToolStarted { name, .. } = &event {
            self.tools.lock().unwrap().push(name.clone());
        }
        if let AgentEvent::TextDelta(text) = event {
            self.text.lock().unwrap().push_str(&text);
        }
    }
}

fn last_tool_result(request: &Value) -> Option<String> {
    request
        .get("messages")?
        .as_array()?
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("tool"))?
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn extract_anchor(request: &Value) -> Option<String> {
    let content = last_tool_result(request)?;
    content
        .lines()
        .find(|line| line.contains("helo world"))?
        .split_once(':')
        .map(|(anchor, _)| anchor.trim().to_string())
}

fn message_roles(request: &Value) -> Vec<String> {
    request
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| message["role"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn user_packet(request: &Value) -> String {
    let Some(content) = request
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .find(|message| message["role"] == json!("user"))
        })
        .and_then(|message| message.get("content"))
    else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn anchor_from_user_text(request: &Value) -> Option<String> {
    anchor_from_user_containing(request, "helo world")
}

fn anchor_from_user_containing(request: &Value, needle: &str) -> Option<String> {
    user_packet(request)
        .lines()
        .find(|line| line.contains(needle))?
        .split_once(':')
        .map(|(anchor, _)| anchor.trim().to_string())
}

#[tokio::test]
async fn test_slice1_e2e_read_edit_loop() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let observed_anchor: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let edit_confirmed = Arc::new(Mutex::new(false));
    let anchor_slot = observed_anchor.clone();
    let confirmed_slot = edit_confirmed.clone();

    let (addr, requests) = spawn_server(move |turn, request| match turn {
        1 => MockResponse::sse(tool_call_body(
            "call_read",
            "read",
            &json!({"path": "foo.txt"}),
        )),
        2 => {
            let anchor = extract_anchor(&request).expect("read tool result with LINE#HASH");
            *anchor_slot.lock().unwrap() = Some(anchor.clone());
            MockResponse::sse(tool_call_body(
                "call_edit",
                "edit",
                &json!({
                    "path": "foo.txt",
                    "ops": [{
                        "op": "replace",
                        "start": anchor,
                        "end": anchor,
                        "content": "hello world"
                    }]
                }),
            ))
        }
        3 => {
            let content = last_tool_result(&request).unwrap_or_default();
            *confirmed_slot.lock().unwrap() =
                content.contains("applied_count") && !content.contains("\"error\"");
            MockResponse::sse(text_body("Fixed typo."))
        }
        other => panic!("unexpected model turn {other}"),
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("e2e-session", &sessions).unwrap();
    let config = BasicLoopConfig::new("mock-model", &workspace).with_max_steps(5);

    run_basic_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("loop completes");

    assert_eq!(
        std::fs::read_to_string(workspace.join("foo.txt")).unwrap(),
        "hello world\n"
    );
    assert!(observed_anchor.lock().unwrap().is_some());
    assert!(*edit_confirmed.lock().unwrap(), "edit was not confirmed");
    assert_eq!(requests.load(Ordering::SeqCst), 3);

    let transcript_path = sessions.join("e2e-session.jsonl");
    let text = std::fs::read_to_string(&transcript_path).unwrap();
    assert!(!text.is_empty());
    for line in text.lines() {
        let entry: Value = serde_json::from_str(line).expect("every transcript line is JSON");
        assert!(entry.get("role").is_some());
        assert!(entry.get("ts").is_some());
    }

    let names = sink.names.lock().unwrap().clone();
    for expected in [
        "SessionStarted",
        "TextDelta",
        "ToolStarted",
        "ToolFinished",
        "UsageUpdated",
        "TurnFinished",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing event {expected} in {names:?}"
        );
    }
    assert!(sink.text.lock().unwrap().contains("Fixed typo."));
    // Usage events must be per-step deltas, not cumulative totals: the sink
    // (TUI, bench) adds them up itself. Turn 1 reported 12/5, turn 2 — 9/3,
    // so the last event must be the second step's 9/3, not the sum 21/8.
    let (uncached_in, output) = sink.last_usage.lock().unwrap().expect("usage seen");
    assert_eq!(
        (uncached_in, output),
        (9, 3),
        "usage events must stay per-step, got cumulative {uncached_in}/{output}"
    );
}

#[tokio::test]
async fn test_basic_loop_asks_approval_for_write_and_denies_when_unanswered() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    struct ApprovalCapturingSink {
        names: Mutex<Vec<String>>,
    }
    impl EventSink for ApprovalCapturingSink {
        fn emit(&self, event: AgentEvent) {
            let name = match &event {
                AgentEvent::ApprovalRequired { .. } => "ApprovalRequired",
                AgentEvent::ToolStarted { .. } => "ToolStarted",
                AgentEvent::ToolFinished { .. } => "ToolFinished",
                AgentEvent::TurnFinished => "TurnFinished",
                _ => return,
            };
            self.names.lock().unwrap().push(name.to_string());
            // Nobody answers the approval request: dropping the reply sender
            // must be treated as a denial.
            if let AgentEvent::ApprovalRequired { reply, .. } = event {
                drop(reply);
            }
        }
    }

    let (addr, requests) = spawn_server(move |turn, _request| match turn {
        1 => MockResponse::sse(tool_call_body(
            "call_write",
            "write",
            &json!({"path": "approved.txt", "content": "nope"}),
        )),
        2 => MockResponse::sse(text_body("Done.")),
        other => panic!("unexpected model turn {other}"),
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace);
    registry.set_approvals(true);
    let sink = ApprovalCapturingSink {
        names: Mutex::new(Vec::new()),
    };
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("approval-session", &sessions).unwrap();
    let config = BasicLoopConfig::new("mock-model", &workspace).with_max_steps(5);

    run_basic_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Write the file",
    )
    .await
    .expect("loop completes");

    assert!(
        !workspace.join("approved.txt").exists(),
        "write must not run without an approval"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let names = sink.names.lock().unwrap().clone();
    assert!(
        names.contains(&"ApprovalRequired".to_string()),
        "basic mode must request approval for write: {names:?}"
    );
    assert!(names.contains(&"TurnFinished".to_string()));
}

#[tokio::test]
async fn test_stateless_e2e_single_user_message_per_step() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let seen_roles: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let roles_slot = seen_roles.clone();

    let (addr, requests) = spawn_server(move |turn, request| {
        roles_slot.lock().unwrap().push(message_roles(&request));
        match turn {
            1 => MockResponse::sse(tool_call_body(
                "call_read",
                "read",
                &json!({"path": "foo.txt"}),
            )),
            2 => {
                let tools = request["tools"].as_array().cloned().unwrap_or_default();
                assert!(
                    !tools.is_empty(),
                    "native tools must be sent in stateless mode"
                );
                let anchor = anchor_from_user_text(&request)
                    .expect("step 2 user message must carry the read output with LINE#HASH");
                MockResponse::sse(tool_call_body(
                    "call_edit",
                    "edit",
                    &json!({
                        "path": "foo.txt",
                        "ops": [{
                            "op": "replace",
                            "start": anchor,
                            "content": "hello world"
                        }]
                    }),
                ))
            }
            3 | 4 => MockResponse::sse(text_body("Fixed: helo -> hello.")),
            other => panic!("unexpected model turn {other}"),
        }
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("stateless-native", &sessions).unwrap();
    let config = StatelessConfig {
        max_steps: 5,
        ..StatelessConfig::new("mock-model", &workspace)
    };

    run_stateless_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("stateless loop completes");

    assert_eq!(
        std::fs::read_to_string(workspace.join("foo.txt")).unwrap(),
        "hello world\n"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 4);

    let seen = seen_roles.lock().unwrap().clone();
    assert_eq!(seen.len(), 4);
    for (index, roles) in seen.iter().enumerate() {
        let non_system: Vec<&String> = roles.iter().filter(|role| *role != "system").collect();
        assert_eq!(
            non_system.len(),
            1,
            "step {} must send exactly one user message, got {roles:?}",
            index + 1
        );
        assert_eq!(non_system[0], "user");
        assert!(
            !roles
                .iter()
                .any(|role| role == "assistant" || role == "tool"),
            "step {} leaked conversation history: {roles:?}",
            index + 1
        );
    }
}

#[tokio::test]
async fn test_stateless_schemaless_text_actions_and_rollback() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let tools_sent: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_anchor: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let tools_slot = tools_sent.clone();
    let anchor_slot = observed_anchor.clone();

    let (addr, requests) = spawn_server(move |turn, request| {
        let has_tools = match request.get("tools") {
            None => false,
            Some(Value::Array(items)) => !items.is_empty(),
            Some(_) => true,
        };
        tools_slot.lock().unwrap().push(has_tools);
        match turn {
            1 => MockResponse::sse(text_body(
                "<trine_thought>read the file</trine_thought>\n```xml\n\
                 <trine_action tool=\"read\">{\"path\":\"foo.txt\"}</trine_action>\n```",
            )),
            2 => MockResponse::sse(text_body("I will now edit the file for you.")),
            3 => {
                let anchor = anchor_from_user_text(&request)
                    .expect("read observation survives the malformed retry");
                *anchor_slot.lock().unwrap() = Some(anchor.clone());
                MockResponse::sse(text_body(&format!(
                    "<trine_action tool=\"edit\" path=\"foo.txt\">\
                     [{{\"op\":\"replace\",\"start\":\"{anchor}\",\"content\":\"hello world\"}}]\
                     </trine_action>"
                )))
            }
            4 | 5 => MockResponse::sse(text_body(
                "<trine_done>Fixed. foo.txt now says hello world.</trine_done>",
            )),
            other => panic!("unexpected model turn {other}"),
        }
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("stateless-schemaless", &sessions).unwrap();
    let config = StatelessConfig {
        max_steps: 6,
        schemaless: true,
        budget: BudgetProfile::Balanced,
        ..StatelessConfig::new("mock-model", &workspace)
    };

    run_stateless_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("schemaless loop completes");

    assert_eq!(
        std::fs::read_to_string(workspace.join("foo.txt")).unwrap(),
        "hello world\n"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 5);
    assert!(observed_anchor.lock().unwrap().is_some());
    let tools_observed = tools_sent.lock().unwrap().clone();
    assert!(
        tools_observed.iter().all(|has| !has),
        "schemaless requests must not carry tool schemas: {tools_observed:?}"
    );
    let names = sink.names.lock().unwrap().clone();
    assert!(names.iter().any(|name| name == "StepError"));
    assert!(sink.text.lock().unwrap().contains("Fixed."));
}

fn gemini_sse(payload: &Value) -> String {
    format!("data: {payload}\r\n\r\n")
}

fn gemini_tool_call_body(name: &str, arguments: &Value) -> Vec<u8> {
    gemini_sse(&json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"functionCall": {"name": name, "args": arguments}}]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 10,
            "candidatesTokenCount": 4,
            "cachedContentTokenCount": 3
        }
    }))
    .into_bytes()
}

fn gemini_per_day_quota_body() -> String {
    json!({
        "error": {
            "code": 429,
            "message": "You exceeded your current quota...",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
                {
                    "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                    "violations": [{
                        "quotaMetric": "generativelanguage.googleapis.com/generate_requests_per_model",
                        "quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier",
                        "quotaValue": "20"
                    }]
                },
                {
                    "@type": "type.googleapis.com/google.rpc.RetryInfo",
                    "retryDelay": "34s"
                }
            ]
        }
    })
    .to_string()
}

#[tokio::test]
async fn test_chaos_injection_quota_and_broken_sse_failover() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let (gemini_addr, gemini_requests) = spawn_server(|turn, _request| match turn {
        1 => MockResponse::sse(gemini_tool_call_body("read", &json!({"path": "foo.txt"}))),
        2 => MockResponse::error(429, gemini_per_day_quota_body()),
        other => panic!("unexpected gemini turn {other}"),
    })
    .await;

    let truncated = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Brok".to_vec();
    let (broken_addr, broken_requests) = spawn_server(move |_, _| {
        MockResponse::broken_sse(truncated.clone(), truncated.len().saturating_sub(4))
    })
    .await;

    let backup2_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = backup2_requests.clone();
    let (backup_addr, backup_requests) = spawn_server(move |turn, request| {
        if let Some(content) = request["messages"][0]["content"].as_str() {
            captured.lock().unwrap().push(content.to_string());
        }
        match turn {
            1 => {
                let anchor = anchor_from_user_text(&request)
                    .expect("backup 2 receives the read observation in the user packet");
                MockResponse::sse(tool_call_body(
                    "call_edit",
                    "edit",
                    &json!({
                        "path": "foo.txt",
                        "ops": [{
                            "op": "replace",
                            "start": anchor,
                            "content": "hello world"
                        }]
                    }),
                ))
            }
            2 | 3 => MockResponse::sse(text_body("Fixed: helo -> hello.")),
            other => panic!("unexpected backup2 turn {other}"),
        }
    })
    .await;

    let primary: Arc<dyn LlmProvider> = Arc::new(GeminiProvider::with_config(GeminiConfig {
        base_url: format!("http://{gemini_addr}/v1beta"),
        api_key: Some("test-key".into()),
        idle_timeout: Duration::from_secs(5),
        ..GeminiConfig::default()
    }));
    let backup1: Arc<dyn LlmProvider> = Arc::new(OpenAiProvider::new(
        format!("http://{broken_addr}/v1"),
        Some("test-key".into()),
    ));
    let backup2: Arc<dyn LlmProvider> = Arc::new(OpenAiProvider::new(
        format!("http://{backup_addr}/v1"),
        Some("test-key".into()),
    ));

    let pool = Arc::new(FallbackPool::new(vec![primary, backup1, backup2]));
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EventSink> = sink.clone();
    pool.attach_sink(sink_dyn);

    let registry = ToolRegistry::new(&workspace);
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("chaos-session", &sessions).unwrap();
    let config = StatelessConfig {
        max_steps: 6,
        budget_locked: false,
        ..StatelessConfig::new("gemini-3.5-flash-lite", &workspace)
    };

    let started = Instant::now();
    run_stateless_loop(
        pool.as_ref(),
        &registry,
        sink.as_ref(),
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("chaos run completes through the fallback pool");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "PerDay RetryInfo must be ignored: run took {elapsed:?}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("foo.txt")).unwrap(),
        "hello world\n"
    );

    let names = sink.names.lock().unwrap().clone();
    let switches = names
        .iter()
        .filter(|name| *name == "ProviderSwitched")
        .count();
    assert!(
        switches >= 2,
        "expected Gemini -> backup1 -> backup2 switches, got {names:?}"
    );
    assert!(sink.text.lock().unwrap().contains("Fixed:"));

    let packets = backup2_requests.lock().unwrap().clone();
    assert_eq!(
        packets.len(),
        3,
        "edit + one soft verification nudge + repeated confirmation"
    );
    for packet in &packets {
        assert!(
            !packet.contains("FAILED ATTEMPTS (DO NOT REPEAT)"),
            "provider failover must not corrupt the ledger: {packet}"
        );
    }

    assert_eq!(gemini_requests.load(Ordering::SeqCst), 2);
    assert_eq!(broken_requests.load(Ordering::SeqCst), 1);
    assert_eq!(backup_requests.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn test_stateless_structured_plan_and_verify_gate_repair() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let (addr, requests) = spawn_server(move |turn, request| {
        let packet = user_packet(&request);
        match turn {
            1 => {
                assert!(
                    packet.contains("OPTIONAL PLAN"),
                    "step 1 offers an optional plan: {packet}"
                );
                MockResponse::sse(text_body(
                    "<trine_plan>\n1. read foo.txt\n2. replace the misspelled word\n</trine_plan>",
                ))
            }
            2 => {
                assert!(
                    packet.contains("REMAINING PLAN")
                        && packet.contains("1. read foo.txt")
                        && packet.contains("2. replace the misspelled word"),
                    "guided step carries the remaining plan as a guide: {packet}"
                );
                MockResponse::sse(tool_call_body(
                    "call_read_1",
                    "read",
                    &json!({"path": "foo.txt"}),
                ))
            }
            3 => {
                let anchor = anchor_from_user_containing(&request, "helo world")
                    .expect("read observation in the user packet");
                MockResponse::sse(tool_call_body(
                    "call_edit_1",
                    "edit",
                    &json!({
                        "path": "foo.txt",
                        "ops": [{
                            "op": "replace",
                            "start": anchor,
                            "content": "helo wrld"
                        }]
                    }),
                ))
            }
            4 => MockResponse::sse(text_body("Done: typo fixed.")),
            5 => {
                assert!(
                    packet.contains("## CommandTail:"),
                    "repair step must carry the verify failure: {packet}"
                );
                assert!(packet.contains("exit 1"), "exit code missing: {packet}");
                assert!(
                    packet.contains("REMAINING PLAN (optional guide, step 5)")
                        && packet.contains("2. replace the misspelled word"),
                    "plan must advance after a successful edit: {packet}"
                );
                MockResponse::sse(tool_call_body(
                    "call_read_2",
                    "read",
                    &json!({"path": "foo.txt"}),
                ))
            }
            6 => {
                let anchor = anchor_from_user_containing(&request, "helo wrld")
                    .expect("fresh read after the failed verify gate");
                MockResponse::sse(tool_call_body(
                    "call_edit_2",
                    "edit",
                    &json!({
                        "path": "foo.txt",
                        "ops": [{
                            "op": "replace",
                            "start": anchor,
                            "content": "hello world"
                        }]
                    }),
                ))
            }
            7 => {
                assert!(
                    !packet.contains("## CommandTail: grep"),
                    "green gate must not be in the packet yet: {packet}"
                );
                MockResponse::sse(text_body("Verified fixed."))
            }
            other => panic!("unexpected structured turn {other}"),
        }
    })
    .await;

    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("structured-session", &sessions).unwrap();
    let config = StatelessConfig {
        max_steps: 8,
        structured: true,
        verify_cmd: Some("grep -q '^hello world$' foo.txt".to_string()),
        max_verify_repairs: 2,
        ..StatelessConfig::new("mock-model", &workspace)
    };

    run_stateless_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("structured loop completes");

    assert_eq!(
        std::fs::read_to_string(workspace.join("foo.txt")).unwrap(),
        "hello world\n"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 7);

    let names = sink.names.lock().unwrap().clone();
    assert!(
        names.iter().any(|name| name == "StepError"),
        "failed verify gate must surface StepError: {names:?}"
    );
    let verify_runs = sink
        .tools
        .lock()
        .unwrap()
        .iter()
        .filter(|name| *name == "verify")
        .count();
    assert_eq!(
        verify_runs, 2,
        "VerifyGate must run twice (fail, then pass)"
    );
    assert!(sink.text.lock().unwrap().contains("Verified fixed."));
}

fn instrument_turn(request: &Value) -> AnthropicTurn {
    anthropic_turn_of(request)
}

fn anthropic_thinking_texts(request: &Value) -> Vec<String> {
    request
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .flat_map(|message| {
                    message
                        .get("content")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .filter(|block| block["type"] == json!("thinking"))
                .filter_map(|block| block["thinking"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn anthropic_tool_use_body() -> Vec<u8> {
    let events = [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 40, "cache_read_input_tokens": 30, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "need to read foo"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-epoch-1"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_read", "name": "read"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"foo.txt\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ];
    anthropic_sse_body(&events)
}

fn anthropic_text_and_tool_body(text: &str) -> Vec<u8> {
    let events = [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 40, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "toolu_read", "name": "read"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"foo.txt\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 20}}),
        json!({"type": "message_stop"}),
    ];
    anthropic_sse_body(&events)
}

fn anthropic_text_body(text: &str) -> Vec<u8> {
    let events = [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 30, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ];
    anthropic_sse_body(&events)
}

fn anthropic_sse_body(events: &[Value]) -> Vec<u8> {
    let mut body = String::new();
    for event in events {
        let name = event["type"].as_str().unwrap_or("message");
        body.push_str(&format!("event: {name}\r\ndata: {event}\r\n\r\n"));
    }
    body.into_bytes()
}

fn anthropic_tool_use_glob_body() -> Vec<u8> {
    let events = [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 50, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_read_2", "name": "read"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"path\":\"foo.txt\"}"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 12}}),
        json!({"type": "message_stop"}),
    ];
    anthropic_sse_body(&events)
}

#[tokio::test]
async fn test_hybrid_epoch_compaction_drops_thinking_signatures() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let heavy: String = (1..=120)
        .map(|line| format!("line {line}: \"noise noise noise\"\n"))
        .collect();
    std::fs::write(workspace.join("foo.txt"), heavy).unwrap();

    let (addr, _, journal) = spawn_server_with_capture(move |_, request| {
        let turn = instrument_turn(&request);
        match turn {
            AnthropicTurn::ThinkingRead => MockResponse::sse(anthropic_tool_use_body()),
            AnthropicTurn::Finished => MockResponse::sse(anthropic_tool_use_glob_body()),
            AnthropicTurn::Done => MockResponse::sse(anthropic_text_body("Finished the task.")),
        }
    })
    .await;

    let provider = AnthropicProvider::with_config(trine::providers::AnthropicConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test-key".into()),
        echo_thinking: true,
        ..trine::providers::AnthropicConfig::default()
    });
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("hybrid-epochs", &sessions).unwrap();
    let config = HybridConfig::new("claude-mock", &workspace)
        .with_epoch_percent(40)
        .with_max_context_tokens(8_000)
        .with_max_steps(4);

    let outcome = run_hybrid_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Read foo.txt and summarize it",
        &mut None,
    )
    .await;
    let outcome = outcome.expect("hybrid loop completes");
    assert_eq!(outcome, RunOutcome::Completed, "{outcome:?}");

    let requests: Vec<Value> = journal
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, request)| request.clone())
        .collect();
    assert_eq!(requests.len(), 3, "{}", requests.len());
    let thinking = |index: usize| anthropic_thinking_texts(&requests[index]);
    assert!(
        thinking(1).iter().any(|text| text == "need to read foo"),
        "append-only epoch must echo thinking back: {:?}",
        thinking(1)
    );
    assert!(
        requests[1].to_string().contains("sig-epoch-1"),
        "the signature must be replayed inside the epoch"
    );
    assert!(
        thinking(2).is_empty(),
        "epoch reset must drop every old thinking block: {:?}",
        thinking(2)
    );
    let epoch_start = user_packet(&requests[2]);
    assert!(!epoch_start.contains("sig-epoch-1"), "{epoch_start}");
    assert!(epoch_start.contains("FRESHLY READ"), "{epoch_start}");
    assert!(
        epoch_start.contains("[read truncated to fit the new epoch]"),
        "the heavy read must be truncated when carried: {epoch_start}"
    );
    assert!(
        !epoch_start.contains("line 120:"),
        "only the head of the fresh read is carried: {epoch_start}"
    );
    assert!(epoch_start.contains("TASK: Read foo.txt"), "{epoch_start}");
    assert!(epoch_start.contains("Continue the task"), "{epoch_start}");
    assert!(epoch_start.contains("foo.txt: read"), "{epoch_start}");
    assert!(sink.text.lock().unwrap().contains("Finished the task."));
}

#[tokio::test]
async fn test_hybrid_failover_starts_clean_epoch_without_foreign_signatures() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let (primary_addr, primary_requests) = spawn_server(|turn, request| match turn {
        1 => MockResponse::sse(anthropic_tool_use_body()),
        2 => {
            assert!(
                request.to_string().contains("sig-epoch-1"),
                "the same epoch must echo its thinking + signature"
            );
            MockResponse::error(503, "{\"error\":{\"type\":\"overloaded_error\"}}")
        }
        other => panic!("unexpected primary turn {other}"),
    })
    .await;

    let backup_packets: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let packets_slot = backup_packets.clone();
    let (backup_addr, backup_requests) = spawn_server(move |turn, request| {
        packets_slot.lock().unwrap().push(request.clone());
        match turn {
            1 => MockResponse::sse(anthropic_text_body("Finished on the backup.")),
            other => panic!("unexpected backup turn {other}"),
        }
    })
    .await;

    let primary: Arc<dyn LlmProvider> = Arc::new(
        AnthropicProvider::with_config(trine::providers::AnthropicConfig {
            base_url: format!("http://{primary_addr}/v1"),
            api_key: Some("test-key".into()),
            echo_thinking: true,
            ..trine::providers::AnthropicConfig::default()
        })
        .with_id("primary-anthropic"),
    );
    let backup: Arc<dyn LlmProvider> = Arc::new(
        AnthropicProvider::new(format!("http://{backup_addr}/v1"), Some("test-key".into()))
            .with_id("backup-anthropic"),
    );
    let providers: Vec<Arc<dyn LlmProvider>> = vec![primary, backup];
    let pool = Arc::new(FallbackPool::new(providers));
    let sink = Arc::new(RecordingSink::default());
    let sink_dyn: Arc<dyn EventSink> = sink.clone();
    pool.attach_sink(sink_dyn);

    let registry = ToolRegistry::new(&workspace);
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("hybrid-failover", &sessions).unwrap();
    let config = HybridConfig::new("mock-model", &workspace).with_max_steps(4);

    let outcome = run_hybrid_loop(
        pool.as_ref(),
        &registry,
        sink.as_ref(),
        &mut transcript,
        &config,
        "Read foo.txt",
        &mut None,
    )
    .await
    .expect("the pool finishes the task on the primary");
    assert_eq!(outcome, RunOutcome::Completed);
    assert_eq!(primary_requests.load(Ordering::SeqCst), 2);
    assert_eq!(backup_requests.load(Ordering::SeqCst), 1);

    let packets = backup_packets.lock().unwrap().clone();
    let packet = packets
        .first()
        .expect("backup receives the replayed request");
    let wire = packet.to_string();
    assert!(
        !wire.contains("sig-epoch-1"),
        "foreign thinking signature reached the new provider: {wire}"
    );
    assert!(
        !wire.contains("need to read foo"),
        "foreign thinking text reached the new provider: {wire}"
    );
    assert_eq!(message_roles(packet), vec!["user"], "{wire}");
    assert!(user_packet(packet).contains("Continue the task"), "{wire}");
    assert!(
        sink.names
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == "ProviderSwitched")
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnthropicTurn {
    ThinkingRead,
    Finished,
    Done,
}

fn anthropic_turn_of(request: &Value) -> AnthropicTurn {
    if user_packet(request).contains("EPOCH 1 SUMMARY") {
        return AnthropicTurn::Done;
    }
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let has_tool_result = messages.iter().any(|message| {
        message["content"].as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block["type"] == json!("tool_result"))
        })
    });
    let calls = messages
        .iter()
        .filter(|message| message["role"] == json!("assistant"))
        .count();
    match (messages.len(), calls, has_tool_result) {
        (1, _, _) => AnthropicTurn::ThinkingRead,
        (_, 1, _) => AnthropicTurn::Finished,
        _ => AnthropicTurn::Done,
    }
}

#[tokio::test]
async fn test_stateless_auto_oracle_escalation_and_verify_exit_code() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "helo world\n").unwrap();

    let oracle_bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let oracle_slot = oracle_bodies.clone();
    let (oracle_addr, _) = spawn_server(move |_, request| {
        oracle_slot.lock().unwrap().push(request);
        MockResponse::sse(
            json!({"content": [{"type": "text", "text": "ORACLE HINT: replace `helo` with `hello`."}]})
                .to_string(),
        )
    })
    .await;

    let model_packets: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let packet_slot = model_packets.clone();
    let (addr, requests) = spawn_server(move |_, request| {
        packet_slot.lock().unwrap().push(user_packet(&request));
        MockResponse::sse(text_body("I think it is fixed."))
    })
    .await;

    let oracle = Arc::new(OracleClient::bridge(
        format!("http://{oracle_addr}/v1/messages"),
        BridgeFormat::AnthropicMessages,
    ));
    let provider = OpenAiProvider::new(format!("http://{addr}/v1"), Some("test-key".into()));
    let registry = ToolRegistry::new(&workspace).with_oracle(oracle.clone());
    assert!(
        registry
            .definitions()
            .iter()
            .any(|def| def.name == "ask_oracle"),
        "ask_oracle must be registered when the oracle is configured"
    );
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("oracle-session", &sessions).unwrap();
    let config = StatelessConfig {
        max_steps: 6,
        structured: true,
        verify_cmd: Some("grep -q '^hello world$' foo.txt".to_string()),
        max_verify_repairs: 2,
        oracle: Some(oracle),
        ..StatelessConfig::new("mock-model", &workspace)
    };

    let outcome = run_stateless_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Fix the typo in foo.txt",
    )
    .await
    .expect("loop finishes with a structured outcome");

    match &outcome {
        RunOutcome::VerifyFailed {
            command, exit_code, ..
        } => {
            assert!(command.contains("grep"), "{outcome:?}");
            assert_ne!(*exit_code, 0, "{outcome:?}");
        }
        other => panic!("expected VerifyFailed, got {other:?}"),
    }
    assert!(!outcome.is_success());
    assert_ne!(outcome.exit_code(), 0);
    assert_eq!(outcome.exit_code(), 2);

    let bodies = oracle_bodies.lock().unwrap().clone();
    assert_eq!(
        bodies.len(),
        2,
        "verify failures >= 2 must escalate to oracle: {bodies:?}"
    );
    assert!(
        bodies[0].get("tools").is_none(),
        "oracle bridge must not send tools"
    );
    let oracle_prompt = bodies[0]["messages"][0]["content"]
        .as_str()
        .unwrap_or_default();
    assert!(oracle_prompt.contains("ALREADY TRIED"), "{oracle_prompt}");
    assert!(oracle_prompt.contains("verify gate"), "{oracle_prompt}");

    let packets = model_packets.lock().unwrap().clone();
    assert!(packets.len() >= 3, "{packets:?}");
    assert!(
        packets[2].contains("RagNote: oracle"),
        "oracle hint must reach the next StepPacket: {}",
        packets[2]
    );
    assert!(packets[2].contains("ORACLE HINT"), "{}", packets[2]);
    assert_eq!(requests.load(Ordering::SeqCst), packets.len());
}

#[tokio::test]
async fn test_bench_runs_baseline_vs_stateless_and_writes_db() {
    let db_dir = tempdir().unwrap();
    let fixed_code = "pub fn add_one(x: i32) -> i32 {\n    x + 1\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n    #[test]\n    fn test_add_one() {\n        assert_eq!(add_one(41), 42);\n    }\n}\n";
    let write_args = json!({
        "path": "src/math.rs",
        "content": fixed_code,
        "overwrite": true
    });

    let (addr, _) = spawn_server(move |_, request| {
        let wire = request.to_string();
        let already_wrote =
            wire.contains("\"role\":\"tool\"") || wire.contains("src/math.rs: write");
        if already_wrote {
            MockResponse::sse(text_body("Fixed add_one in src/math.rs."))
        } else {
            MockResponse::sse(tool_call_body("call_write", "write", &write_args))
        }
    })
    .await;

    let provider: Arc<dyn LlmProvider> = Arc::new(OpenAiProvider::new(
        format!("http://{addr}/v1"),
        Some("test-key".into()),
    ));
    let task = trine::bench::builtin_tasks().into_iter().next().unwrap();
    let cfg = trine::bench::BenchConfig {
        tasks: vec![task],
        modes: vec![
            trine::bench::BenchMode::Basic,
            trine::bench::BenchMode::Stateless,
        ],
        models: vec![trine::bench::BenchModelSpec {
            preset_name: "mock/gpt".to_string(),
            model: "mock-model".to_string(),
            provider,
            pricing: trine::bench::ModelPricing::default(),
            max_context_tokens: 128_000,
            temperature: 0.0,
            num_ctx: None,
        }],
        db_workspace: Some(db_dir.path().to_path_buf()),
    };

    let results = trine::bench::run_benchmark(&cfg).await;
    assert_eq!(results.len(), 2, "{results:?}");
    for r in &results {
        assert!(r.passed, "expected passed=true for {}: {r:?}", r.mode);
        assert!(r.uncached_in > 0, "{r:?}");
        assert!(r.output_tokens > 0, "{r:?}");
        assert!(r.wall_clock_ms > 0, "{r:?}");
    }

    #[cfg(feature = "memory")]
    {
        let store = trine::memory::MemoryStore::open(db_dir.path()).unwrap();
        let rows = store.list_bench_runs(10).unwrap();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows.iter().all(|r| r.passed));
    }
}

#[tokio::test]
async fn test_auto_mode_asks_for_a_missing_summary_and_completes() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "hello\n").unwrap();

    let (addr, _, journal) = spawn_server_with_capture(move |turn, _request| match turn {
        1 => MockResponse::sse(anthropic_text_and_tool_body("reading foo")),
        2 => MockResponse::sse(anthropic_text_body(
            "<summary>read foo.txt</summary> finished",
        )),
        other => panic!("unexpected turn {other}"),
    })
    .await;

    let provider = AnthropicProvider::with_config(trine::providers::AnthropicConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test-key".into()),
        ..trine::providers::AnthropicConfig::default()
    });
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("auto-mode", &sessions).unwrap();
    let config = HybridConfig::new("claude-mock", &workspace)
        .with_auto(true)
        .with_max_steps(4);

    let outcome = run_hybrid_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Read foo.txt",
        &mut None,
    )
    .await
    .expect("auto loop completes");
    assert_eq!(outcome, RunOutcome::Completed, "{outcome:?}");

    let requests: Vec<Value> = journal
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, request)| request.clone())
        .collect();
    assert_eq!(requests.len(), 2, "{}", requests.len());
    assert!(
        requests[0].to_string().contains("AUTO MODE"),
        "auto mode must carry its system-prompt suffix"
    );
    assert!(
        requests[1]
            .to_string()
            .contains("AUTO: the last step had no <summary>"),
        "the missing summary must be nudged once: {}",
        user_packet(&requests[1])
    );
    assert!(sink.text.lock().unwrap().contains("finished"));
}

#[tokio::test]
async fn test_auto_schemaless_text_actions_work_without_tool_schemas() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("foo.txt"), "hello text protocol\n").unwrap();

    let (addr, _, journal) = spawn_server_with_capture(move |turn, _request| match turn {
        1 => MockResponse::sse(anthropic_text_body(
            "<summary>reading foo</summary>\n<trine_action tool=\"read\">{\"path\":\"foo.txt\"}</trine_action>",
        )),
        2 => MockResponse::sse(anthropic_text_body("<trine_done>all done</trine_done>")),
        other => panic!("unexpected turn {other}"),
    })
    .await;

    let provider = AnthropicProvider::with_config(trine::providers::AnthropicConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test-key".into()),
        ..trine::providers::AnthropicConfig::default()
    });
    let registry = ToolRegistry::new(&workspace);
    let sink = RecordingSink::default();
    let sessions = workspace.join(".trine/sessions");
    let mut transcript = JsonlTranscript::new("auto-text", &sessions).unwrap();
    let mut config = HybridConfig::new("claude-mock", &workspace)
        .with_auto(true)
        .with_max_steps(4);
    config.schemaless = true;

    let outcome = run_hybrid_loop(
        &provider,
        &registry,
        &sink,
        &mut transcript,
        &config,
        "Read foo.txt",
        &mut None,
    )
    .await
    .expect("schemaless auto loop completes");
    assert_eq!(outcome, RunOutcome::Completed, "{outcome:?}");

    let requests: Vec<Value> = journal
        .lock()
        .unwrap()
        .iter()
        .map(|(_, _, request)| request.clone())
        .collect();
    assert_eq!(requests.len(), 2, "{}", requests.len());
    assert!(
        requests[0]
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(|tools| tools.is_empty()),
        "the schemaless request must not carry tool schemas: {}",
        requests[0]
    );
    assert!(
        requests[0].to_string().contains("<trine_action"),
        "the text protocol rules must be in the system prompt"
    );
    let second = requests[1].to_string();
    assert!(
        second.contains("[read result]") && second.contains("hello text protocol"),
        "the tool result must come back as plain text: {second}"
    );
    assert!(sink.text.lock().unwrap().contains("all done"));
}

#![cfg(not(feature = "lts"))]

//! The classic Colosseum agent loop running inside trine.
//!
//! `agent.c` is the Colosseum harness loop; `colo-core/src/trine-agent.c`
//! builds the Session/Config/Profile/ToolContext it expects. This test drives
//! one turn against an in-process SSE server that answers in the `&`
//! protocol, proving the loop, protocol parser and tool plumbing are live.

use std::ffi::{CStr, c_char, c_void};
use std::sync::Mutex;

use colo_core_sys::{AGENT_DONE, AgentCallbacks, ColoAgent};

struct Events {
    text: Mutex<Vec<String>>,
    status: Mutex<Vec<String>>,
}

unsafe extern "C" fn on_text(text: *const c_char, userdata: *mut c_void) {
    let events = unsafe { &*(userdata as *const Events) };
    let text = if text.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    };
    if !text.is_empty() {
        events.text.lock().unwrap().push(text);
    }
}

unsafe extern "C" fn on_status(status: *const c_char, userdata: *mut c_void) {
    let events = unsafe { &*(userdata as *const Events) };
    let status = if status.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(status) }
            .to_string_lossy()
            .into_owned()
    };
    if !status.is_empty() {
        events.status.lock().unwrap().push(status);
    }
}

async fn spawn_sse_server() -> std::net::SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let Ok(n) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                    if let Some(position) =
                        buffer.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        break position + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                    })
                    .unwrap_or(0);
                while buffer.len() < header_end + length {
                    let Ok(n) = socket.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..n]);
                }
                let reply = if head.starts_with("GET") {
                    let body = r#"{"data":[{"id":"mock"}]}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    let protocol = "&say hello from colo\n&final done\n&end\n";
                    let chunk = serde_json::json!({
                        "choices": [{"index": 0, "delta": {"content": protocol}}]
                    });
                    let finish = serde_json::json!({
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    });
                    let body = format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = socket.write_all(reply.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread")]
async fn colosseum_agent_loop_runs_a_turn_inside_trine() {
    let state = tempfile::tempdir().unwrap();
    // The C config layer reads XDG paths; isolate them in this process.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", state.path()) };
    unsafe { std::env::set_var("XDG_STATE_HOME", state.path()) };
    let workspace = tempfile::tempdir().unwrap();
    let addr = spawn_sse_server().await;

    let agent = ColoAgent::new(
        workspace.path(),
        "mock-model",
        &format!("http://{addr}/v1"),
        Some("test-key"),
    )
    .expect("agent initializes");

    let events = Box::new(Events {
        text: Mutex::new(Vec::new()),
        status: Mutex::new(Vec::new()),
    });
    let callbacks = AgentCallbacks {
        on_text: Some(on_text),
        on_reasoning: None,
        on_status: Some(on_status),
        on_tool_start: None,
        on_tool_result: None,
        on_step_done: None,
        userdata: (&*events as *const Events).cast_mut().cast(),
    };
    let outcome = agent.run("say hello", &callbacks);
    assert_eq!(
        outcome,
        AGENT_DONE,
        "outcome {outcome}, error: {:?}",
        agent.last_error()
    );
    let text = events.text.lock().unwrap().join("");
    assert!(text.contains("hello"), "text events: {text:?}");
    assert!(text.contains("done"), "text events: {text:?}");
    assert!(!events.status.lock().unwrap().is_empty());
}

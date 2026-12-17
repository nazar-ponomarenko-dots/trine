use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use trine::core::types::{ContentBlock, Message, ProviderErrorKind, Role, WatchdogKind};
use trine::providers::anthropic::{AnthropicConfig, AnthropicProvider};
use trine::providers::openai::{OpenAiConfig, OpenAiProvider};
use trine::providers::{LlmProvider, ProviderRequest, StreamEvent};

async fn serve_stream<F, Fut>(body: F) -> SocketAddr
where
    F: FnOnce(TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = socket.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n";
        if socket.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        body(socket).await;
    });
    addr
}

fn request() -> ProviderRequest {
    ProviderRequest::new(
        "test-model",
        "system",
        vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: "hi".into() }],
            tool_calls: None,
        }],
    )
}

fn openai(addr: SocketAddr, idle_timeout: Duration) -> OpenAiProvider {
    OpenAiProvider::with_config(OpenAiConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test".into()),
        idle_timeout,
        ..OpenAiConfig::default()
    })
}

fn anthropic(addr: SocketAddr, idle_timeout: Duration) -> AnthropicProvider {
    AnthropicProvider::with_config(AnthropicConfig {
        base_url: format!("http://{addr}/v1"),
        api_key: Some("test".into()),
        idle_timeout,
        ..AnthropicConfig::default()
    })
}

async fn expect_stream_error(
    provider: &dyn LlmProvider,
) -> (ProviderErrorKind, Option<WatchdogKind>) {
    let mut stream = provider.stream(request()).await.expect("response headers");
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            if let StreamEvent::Error(error) = event {
                return (error.kind, error.watchdog);
            }
        }
        panic!("stream ended without an error event");
    })
    .await
    .expect("watchdog must fire promptly")
}

use futures_util::StreamExt;

#[tokio::test]
async fn silent_stream_trips_idle_watchdog() {
    let addr = serve_stream(|socket| async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        drop(socket);
    })
    .await;
    let provider = openai(addr, Duration::from_millis(100));
    let (kind, watchdog) = expect_stream_error(&provider).await;
    assert_eq!(kind, ProviderErrorKind::TransportBroken);
    assert_eq!(watchdog, Some(WatchdogKind::Idle));
}

#[tokio::test]
async fn openai_keepalive_only_stream_trips_no_progress_watchdog() {
    let addr = serve_stream(|mut socket| async move {
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if socket.write_all(b": keepalive\n\n").await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    let provider = openai(addr, Duration::from_millis(100));
    let (kind, watchdog) = expect_stream_error(&provider).await;
    assert_eq!(kind, ProviderErrorKind::TransportBroken);
    assert_eq!(watchdog, Some(WatchdogKind::NoProgress));
}

#[tokio::test]
async fn anthropic_ping_only_stream_trips_no_progress_watchdog() {
    let addr = serve_stream(|mut socket| async move {
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let ping = b"event: ping\ndata: {\"type\":\"ping\"}\n\n";
            if socket.write_all(ping).await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    })
    .await;
    let provider = anthropic(addr, Duration::from_millis(100));
    let (kind, watchdog) = expect_stream_error(&provider).await;
    assert_eq!(kind, ProviderErrorKind::TransportBroken);
    assert_eq!(watchdog, Some(WatchdogKind::NoProgress));
}

#[tokio::test]
async fn real_model_progress_resets_the_no_progress_watchdog() {
    let addr = serve_stream(|mut socket| async move {
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if socket.write_all(b": keepalive\n\n").await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        let text = b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
        if socket.write_all(text).await.is_err() {
            return;
        }
        let _ = socket.flush().await;
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            if socket.write_all(b": keepalive\n\n").await.is_err() {
                return;
            }
            let _ = socket.flush().await;
        }
        let done = b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let _ = socket.write_all(done).await;
        let _ = socket.flush().await;
    })
    .await;
    let provider = openai(addr, Duration::from_millis(200));
    let mut stream = provider.stream(request()).await.expect("response headers");
    let mut text = String::new();
    let done = tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(event) = stream.next().await {
            match event {
                StreamEvent::TextDelta(delta) => text.push_str(&delta),
                StreamEvent::Done { .. } => return true,
                StreamEvent::Error(error) => panic!("unexpected watchdog error: {error:?}"),
                _ => {}
            }
        }
        false
    })
    .await
    .expect("stream must finish before the test timeout");
    assert!(done, "stream ended without a Done event");
    assert_eq!(text, "hi");
}

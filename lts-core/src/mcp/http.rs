//! Streamable HTTP MCP transport: POST JSON-RPC to one endpoint, accept a
//! JSON body or an SSE response, and remember `Mcp-Session-Id`.
//!
//! A 401 is surfaced with a hint; when OAuth refresh credentials are
//! configured the transport refreshes once and retries.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

use super::transport::{McpTransport, async_trait};

pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SSE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct OAuthRefresh {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    pub refresh_token: String,
}

pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: HashMap<String, String>,
    session_id: Mutex<Option<String>>,
    bearer: Mutex<Option<String>>,
    refresh: Option<OAuthRefresh>,
    request_timeout: Duration,
}

impl HttpTransport {
    pub fn new(url: impl Into<String>, headers: HashMap<String, String>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("failed to build reqwest client");
        let mut headers = headers;
        // A conventional Authorization header becomes the managed bearer.
        let bearer = headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| {
                value
                    .strip_prefix("Bearer ")
                    .unwrap_or(value)
                    .trim()
                    .to_string()
            });
        headers.retain(|key, _| !key.eq_ignore_ascii_case("authorization"));
        Self {
            client,
            url: url.into(),
            headers,
            session_id: Mutex::new(None),
            bearer: Mutex::new(bearer),
            refresh: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    pub fn with_oauth_refresh(mut self, refresh: OAuthRefresh) -> Self {
        if !refresh.token_url.is_empty() && !refresh.refresh_token.is_empty() {
            self.refresh = Some(refresh);
        }
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    fn bearer(&self) -> Option<String> {
        self.bearer.lock().ok().and_then(|bearer| bearer.clone())
    }

    async fn refresh_token(&self) -> Result<(), String> {
        let Some(refresh) = self.refresh.as_ref() else {
            return Err("no refresh credentials configured".to_string());
        };
        let form = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}",
            form_encode(&refresh.refresh_token),
            form_encode(&refresh.client_id)
        );
        let mut request = self
            .client
            .post(&refresh.token_url)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form);
        if let Some(secret) = refresh.client_secret.as_deref() {
            request = request.basic_auth(&refresh.client_id, Some(secret));
        }
        let response = request
            .send()
            .await
            .map_err(|error| format!("OAuth refresh failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "OAuth refresh rejected: HTTP {}",
                response.status()
            ));
        }
        let value: Value = response
            .json()
            .await
            .map_err(|error| format!("OAuth refresh body invalid: {error}"))?;
        let token = value
            .get("access_token")
            .and_then(Value::as_str)
            .ok_or("OAuth refresh returned no access_token")?;
        if let Ok(mut bearer) = self.bearer.lock() {
            *bearer = Some(token.to_string());
        }
        Ok(())
    }

    async fn post(&self, body: &Value) -> Result<reqwest::Response, String> {
        let mut request = self
            .client
            .post(&self.url)
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(self.request_timeout)
            .json(body);
        for (key, value) in &self.headers {
            request = request.header(key.as_str(), value.as_str());
        }
        if let Some(bearer) = self.bearer() {
            request = request.bearer_auth(bearer);
        }
        if let Some(session) = self.session_id.lock().ok().and_then(|s| s.clone()) {
            request = request.header("Mcp-Session-Id", session);
        }
        request
            .send()
            .await
            .map_err(|error| format!("MCP HTTP request failed: {error}"))
    }
}

#[async_trait]
impl McpTransport for HttpTransport {
    async fn request(&self, request: Value) -> Result<Value, String> {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let mut response = self.post(&request).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED && self.refresh.is_some() {
            self.refresh_token().await?;
            response = self.post(&request).await?;
        }
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            && let Ok(mut slot) = self.session_id.lock()
        {
            *slot = Some(session);
        }
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(
                "MCP server returned 401: set an Authorization header or OAuth refresh credentials"
                    .to_string(),
            );
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(format!(
                "MCP HTTP {}: {}",
                status.as_u16(),
                body.chars().take(300).collect::<String>().trim()
            ));
        }
        let is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.contains("text/event-stream"))
            .unwrap_or(false);
        if is_sse {
            read_sse_response(response, &id).await
        } else if status == reqwest::StatusCode::ACCEPTED {
            Ok(Value::Null)
        } else {
            let value: Value = response
                .json()
                .await
                .map_err(|error| format!("MCP HTTP body is not JSON: {error}"))?;
            Ok(value)
        }
    }

    async fn notify(&self, notification: Value) -> Result<(), String> {
        let response = self.post(&notification).await?;
        if !response.status().is_success() && response.status() != reqwest::StatusCode::ACCEPTED {
            return Err(format!(
                "MCP notification rejected: HTTP {}",
                response.status()
            ));
        }
        Ok(())
    }

    async fn close(&self) {
        if let Ok(mut slot) = self.session_id.lock() {
            *slot = None;
        }
    }
}

/// Percent-encode a form value (`application/x-www-form-urlencoded`).
fn form_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Read an SSE stream until the response for `id` arrives. Servers may
/// interleave notifications and keep the stream open, so stop at the match.
async fn read_sse_response(response: reqwest::Response, id: &Value) -> Result<Value, String> {
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut data = String::new();
    let mut total = 0usize;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("MCP SSE stream broken: {error}"))?;
        total += chunk.len();
        if total > MAX_SSE_BYTES {
            return Err("MCP SSE response too large".to_string());
        }
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(newline) = buffer.find('\n') {
            let line = buffer[..newline].trim_end_matches('\r').to_string();
            buffer.drain(..newline + 1);
            if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            } else if line.is_empty() && !data.is_empty() {
                let payload = std::mem::take(&mut data);
                let Ok(value) = serde_json::from_str::<Value>(&payload) else {
                    continue;
                };
                if value.get("id") == Some(id) {
                    return Ok(value);
                }
            }
        }
    }
    Err("MCP SSE stream ended without a matching response".to_string())
}

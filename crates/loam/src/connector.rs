//! Native Loam/MCP client for the canonical Geode connector broker.
//!
//! The broker performs the provider call and validates the signed delegation.
//! This module never decodes identity, tenant, consent, or grant claims from a
//! local file or caller-authored context: it forwards the signed delegation
//! token presented to the authenticated MCP request and projects the broker's
//! consent-filtered tool catalog. No provider token crosses this boundary.

use std::collections::HashMap;
use std::io::{BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
pub struct GeodeConnectorClient {
    socket: PathBuf,
}

#[derive(Clone, Debug)]
pub struct BrokerReply {
    pub ok: bool,
    pub status: Option<String>,
    pub payload: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorClientError {
    pub status: Option<String>,
    pub message: String,
}

impl std::fmt::Display for ConnectorClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ConnectorClientError {}

impl GeodeConnectorClient {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    pub fn from_env() -> Self {
        if let Some(path) = std::env::var_os("GEODE_SOCKET").filter(|value| !value.is_empty()) {
            return Self::new(PathBuf::from(path));
        }
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        Self::new(home.join(".geode/geode.sock"))
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    fn request(&self, body: Value) -> Result<BrokerReply, ConnectorClientError> {
        let mut stream = UnixStream::connect(&self.socket).map_err(|_| ConnectorClientError {
            status: Some("unauthorized".into()),
            message: "geode connector broker is unavailable".into(),
        })?;
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let mut encoded = serde_json::to_vec(&body).map_err(|_| ConnectorClientError {
            status: None,
            message: "connector request could not be encoded".into(),
        })?;
        encoded.push(b'\n');
        stream
            .write_all(&encoded)
            .map_err(|_| ConnectorClientError {
                status: Some("unauthorized".into()),
                message: "geode connector broker write failed".into(),
            })?;
        let mut response = Vec::new();
        stream
            .take(MAX_RESPONSE_BYTES)
            .read_to_end(&mut response)
            .map_err(|_| ConnectorClientError {
                status: Some("unauthorized".into()),
                message: "geode connector broker read failed".into(),
            })?;
        let value: Value = serde_json::from_slice(&response).map_err(|_| ConnectorClientError {
            status: None,
            message: "geode connector broker returned an invalid response".into(),
        })?;
        Ok(BrokerReply {
            ok: value.get("ok").and_then(Value::as_bool).unwrap_or(false),
            status: value
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned),
            payload: value.get("payload").cloned(),
            error: value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    pub fn status(&self, delegation: &str) -> Result<BrokerReply, ConnectorClientError> {
        self.request(json!({"op": "connector_status", "delegation": delegation}))
    }

    pub fn list(&self, delegation: &str) -> Result<BrokerReply, ConnectorClientError> {
        self.request(json!({"op": "connector_list", "delegation": delegation}))
    }

    pub fn invoke(
        &self,
        delegation: &str,
        provider: &str,
        operation: &str,
        arguments: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<BrokerReply, ConnectorClientError> {
        let mut body = json!({
            "op": "connector_invoke",
            "delegation": delegation,
            "provider": provider,
            "operation": operation,
            "arguments": arguments,
        });
        if let Some(key) = idempotency_key {
            body["idempotency_key"] = json!(key);
        }
        self.request(body)
    }
}

/// Converts a broker capability id into a stable MCP tool name.
pub fn mcp_tool_name(capability_id: &str) -> String {
    capability_id.replace('.', "_")
}

fn resolve_delegation(request: &Value, supplied: Option<&str>) -> Option<String> {
    if let Some(value) = supplied.map(str::trim).filter(|value| !value.is_empty()) {
        return Some(value.to_owned());
    }
    request
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get("delegation"))
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .get("_meta")
                .and_then(|meta| meta.get("delegation"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Minimal JSON-RPC MCP surface over the connector broker.
pub struct ConnectorMcp {
    client: GeodeConnectorClient,
}

impl ConnectorMcp {
    pub fn new(client: GeodeConnectorClient) -> Self {
        Self { client }
    }

    fn error_code(status: Option<&str>) -> i64 {
        match status {
            Some("unauthorized") => -32003,
            Some("missing") => -32005,
            Some("revoked") => -32006,
            Some("refresh_required") => -32007,
            _ => -32004,
        }
    }

    fn error_response(id: Value, status: Option<String>, message: String) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": Self::error_code(status.as_deref()),
                "message": message,
                "data": { "status": status }
            }
        })
    }

    fn list_tools(&self, delegation: &str) -> Result<Vec<Value>, ConnectorClientError> {
        let reply = self.client.list(delegation)?;
        if !reply.ok {
            return Err(ConnectorClientError {
                status: reply.status,
                message: reply
                    .error
                    .unwrap_or_else(|| "connector list denied".into()),
            });
        }
        let tools = reply
            .payload
            .as_ref()
            .and_then(|payload| payload.get("tools"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(tools
            .into_iter()
            .map(|tool| {
                let id = tool.get("id").and_then(Value::as_str).unwrap_or_default();
                let effect = tool.get("effect").and_then(Value::as_str).unwrap_or("read");
                let read_only = effect == "read";
                json!({
                    "name": mcp_tool_name(id),
                    "description": tool.get("description").cloned().unwrap_or(Value::Null),
                    "inputSchema": tool.get("input_schema").cloned().unwrap_or_else(|| json!({"type":"object"})),
                    "annotations": {
                        "readOnlyHint": read_only,
                        "destructiveHint": false,
                        "idempotentHint": tool.get("idempotent").and_then(Value::as_bool).unwrap_or(false)
                    },
                    "x-connector-capability": id,
                    "x-connector-effect": effect,
                })
            })
            .collect())
    }

    fn call_tool(&self, params: &Value, delegation: &str) -> Result<Value, ConnectorClientError> {
        let name =
            params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| ConnectorClientError {
                    status: Some("missing".into()),
                    message: "tool name is required".into(),
                })?;
        let reply = self.client.list(delegation)?;
        if !reply.ok {
            return Err(ConnectorClientError {
                status: reply.status,
                message: reply
                    .error
                    .unwrap_or_else(|| "connector discovery denied".into()),
            });
        }
        let tools = reply
            .payload
            .as_ref()
            .and_then(|payload| payload.get("tools"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let capability = tools
            .iter()
            .find(|tool| {
                tool.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| mcp_tool_name(id) == name)
            })
            .ok_or_else(|| ConnectorClientError {
                status: match reply.status.as_deref() {
                    Some("connected") | None => Some("unauthorized".into()),
                    Some(_) => reply.status.clone(),
                },
                message: format!("tool is not in the current consent-filtered catalog: {name}"),
            })?;
        let provider = capability
            .get("provider")
            .and_then(Value::as_str)
            .ok_or_else(|| ConnectorClientError {
                status: None,
                message: "capability has no provider".into(),
            })?;
        let operation = capability
            .get("operation")
            .and_then(Value::as_str)
            .ok_or_else(|| ConnectorClientError {
                status: None,
                message: "capability has no operation".into(),
            })?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let idempotency_key = params
            .get("_meta")
            .and_then(|meta| meta.get("idempotency_key"))
            .and_then(Value::as_str);
        let reply =
            self.client
                .invoke(delegation, provider, operation, &arguments, idempotency_key)?;
        if !reply.ok {
            return Err(ConnectorClientError {
                status: reply.status,
                message: reply
                    .error
                    .unwrap_or_else(|| "connector invocation denied".into()),
            });
        }
        Ok(reply.payload.unwrap_or(Value::Null))
    }

    /// Handle one JSON-RPC request with a signed delegation supplied either by
    /// the authenticated transport or request `_meta.delegation`. The broker
    /// verifies the token; this layer never trusts an unsigned context file.
    pub fn handle_jsonrpc(
        &self,
        request: &Value,
        supplied_delegation: Option<&str>,
    ) -> Option<Value> {
        let id = request.get("id").cloned();
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if method.starts_with("notifications/") || id.is_none() {
            return None;
        }
        let id = id.unwrap_or(Value::Null);
        Some(match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "loam-connector-mcp", "version": env!("CARGO_PKG_VERSION")}
                }
            }),
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "tools/list" => {
                let Some(delegation) = resolve_delegation(request, supplied_delegation) else {
                    return Some(Self::error_response(
                        id,
                        Some("unauthorized".into()),
                        "signed delegation token is required".into(),
                    ));
                };
                match self.list_tools(&delegation) {
                    Ok(tools) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"tools": tools}
                    }),
                    Err(error) => Self::error_response(id, error.status, error.message),
                }
            }
            "tools/call" => {
                let Some(delegation) = resolve_delegation(request, supplied_delegation) else {
                    return Some(Self::error_response(
                        id,
                        Some("unauthorized".into()),
                        "signed delegation token is required".into(),
                    ));
                };
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                match self.call_tool(&params, &delegation) {
                    Ok(payload) => {
                        let text =
                            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": text}],
                                "structuredContent": payload,
                                "isError": false
                            }
                        })
                    }
                    Err(error) => Self::error_response(id, error.status, error.message),
                }
            }
            other => Self::error_response(id, None, format!("method not found: {other}")),
        })
    }
}

/// Run the stdio MCP loop. Each request must carry a signed delegation in
/// `params._meta.delegation` (or top-level `_meta.delegation`) for tool access.
pub fn serve_stdio(client: GeodeConnectorClient) -> anyhow::Result<()> {
    let mcp = ConnectorMcp::new(client);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": format!("parse error: {error}")}
                });
                writeln!(stdout, "{response}")?;
                stdout.flush()?;
                continue;
            }
        };
        if let Some(response) = mcp.handle_jsonrpc(&request, None) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

fn http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    body: &str,
    content_type: &str,
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> std::io::Result<Option<HttpRequest>> {
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            return Ok(None);
        }
        data.extend_from_slice(&buf[..read]);
        if data.len() > MAX_HTTP_BODY_BYTES + 64 * 1024 {
            return Ok(None);
        }
        if let Some(pos) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
    }
    let headers_text = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = headers_text.lines();
    let Some(request_line) = lines.next() else {
        return Ok(None);
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_ascii_uppercase();
    let path = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_HTTP_BODY_BYTES {
        return Ok(None);
    }
    let body_start = header_end + 4;
    while data.len() < body_start + content_length {
        let read = stream.read(&mut buf)?;
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buf[..read]);
    }
    let body = data
        .get(body_start..body_start + content_length.min(data.len().saturating_sub(body_start)))
        .unwrap_or_default()
        .to_vec();
    Ok(Some(HttpRequest {
        method,
        path,
        headers,
        body,
    }))
}

fn delegation_header(headers: &HashMap<String, String>) -> Option<String> {
    if let Some(value) = headers
        .get("x-mycelium-delegation")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    {
        return Some(value.to_owned());
    }
    headers
        .get("authorization")
        .and_then(|value| value.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn handle_http_connection(mut stream: TcpStream, mcp: &ConnectorMcp) {
    let request = match read_http_request(&mut stream) {
        Ok(Some(request)) => request,
        _ => {
            let _ = http_response(
                &mut stream,
                400,
                "Bad Request",
                r#"{"error":"bad_request"}"#,
                "application/json",
            );
            return;
        }
    };
    let HttpRequest {
        method,
        path,
        headers,
        body,
    } = request;
    if method == "GET" && path == "/health" {
        let _ = http_response(
            &mut stream,
            200,
            "OK",
            r#"{"ok":true,"service":"loam-mcp-connector","auth":"signed-delegation"}"#,
            "application/json",
        );
        return;
    }
    if method != "POST" || path != "/mcp" {
        let _ = http_response(
            &mut stream,
            404,
            "Not Found",
            r#"{"error":"not_found"}"#,
            "application/json",
        );
        return;
    }
    let Some(delegation) = delegation_header(&headers) else {
        let _ = http_response(
            &mut stream,
            401,
            "Unauthorized",
            r#"{"error":"unauthorized","message":"signed delegation token required"}"#,
            "application/json",
        );
        return;
    };
    let request: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => {
            let response = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32700, "message": format!("parse error: {error}")}
            });
            let _ = http_response(
                &mut stream,
                400,
                "Bad Request",
                &response.to_string(),
                "application/json",
            );
            return;
        }
    };
    match mcp.handle_jsonrpc(&request, Some(&delegation)) {
        Some(response) => {
            let _ = http_response(
                &mut stream,
                200,
                "OK",
                &response.to_string(),
                "application/json",
            );
        }
        None => {
            let _ = http_response(&mut stream, 204, "No Content", "", "application/json");
        }
    }
}

/// Serve an authenticated MCP HTTP surface. Requests to `/mcp` must carry a
/// short-lived signed delegation in `Authorization: Bearer` or
/// `x-mycelium-delegation`; the broker verifies the signature and claims.
pub fn serve_http(client: GeodeConnectorClient, bind: &str) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind)?;
    let mcp = std::sync::Arc::new(ConnectorMcp::new(client));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let mcp = std::sync::Arc::clone(&mcp);
        std::thread::spawn(move || handle_http_connection(stream, &mcp));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::{Arc, Mutex};

    fn fake_broker(
        reply: Value,
    ) -> (
        tempfile::TempDir,
        PathBuf,
        std::thread::JoinHandle<()>,
        Arc<Mutex<Vec<Value>>>,
    ) {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("geode.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                seen_thread.lock().unwrap().push(request);
                let mut stream = stream;
                let body = format!("{}\n", reply);
                let _ = stream.write_all(body.as_bytes());
            }
        });
        (dir, socket, thread, seen)
    }

    #[test]
    fn maps_broker_tool_to_mcp_and_forwards_signed_delegation_only() {
        let tool_reply = json!({
            "ok": true,
            "payload": {
                "status": "connected",
                "tools": [{
                    "id": "github.identity",
                    "provider": "github",
                    "operation": "identity",
                    "effect": "read",
                    "description": "identity",
                    "required_scope": "mcp:read",
                    "required_oauth_scopes": ["read:user"],
                    "idempotent": true,
                    "input_schema": {"type":"object"}
                }]
            }
        });
        let call_reply = json!({
            "ok": true,
            "payload": {
                "status": "connected",
                "provider": "github",
                "operation": "identity",
                "data": {"id": 42, "login": "fixture"},
                "replayed": false
            }
        });
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("geode.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                seen_thread.lock().unwrap().push(request.clone());
                let reply = if request.get("op").and_then(Value::as_str) == Some("connector_invoke")
                {
                    call_reply.clone()
                } else {
                    tool_reply.clone()
                };
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });
        let client = GeodeConnectorClient::new(&socket);
        let mcp = ConnectorMcp::new(client);
        let list = mcp
            .handle_jsonrpc(
                &json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
                Some("signed-delegation-token"),
            )
            .unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "github_identity");
        assert_eq!(
            list["result"]["tools"][0]["annotations"]["readOnlyHint"],
            true
        );
        let call = mcp
            .handle_jsonrpc(
                &json!({
                    "jsonrpc":"2.0","id":2,"method":"tools/call",
                    "params":{"name":"github_identity","arguments":{}},
                    "_meta":{"delegation":"signed-delegation-token"}
                }),
                None,
            )
            .unwrap();
        assert_eq!(
            call["result"]["structuredContent"]["data"]["login"],
            "fixture"
        );
        assert!(!call.to_string().contains("access_token"));
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests
                .iter()
                .all(|request| request["delegation"] == "signed-delegation-token")
        );
        assert!(
            requests
                .iter()
                .all(|request| request.get("context").is_none())
        );
        let _ = thread;
    }

    #[test]
    fn missing_delegation_is_denied_before_broker_and_denial_status_preserved() {
        let (dir, socket, thread, seen) = fake_broker(json!({
            "ok": false,
            "status": "revoked",
            "error": "connector status revoked: revoked"
        }));
        let mcp = ConnectorMcp::new(GeodeConnectorClient::new(&socket));
        let missing = mcp
            .handle_jsonrpc(
                &json!({"jsonrpc":"2.0","id":7,"method":"tools/list","params":{}}),
                None,
            )
            .unwrap();
        assert_eq!(missing["error"]["code"], -32003);
        assert_eq!(missing["error"]["data"]["status"], "unauthorized");
        assert!(seen.lock().unwrap().is_empty());

        let denied = mcp
            .handle_jsonrpc(
                &json!({"jsonrpc":"2.0","id":8,"method":"tools/list","params":{}}),
                Some("expired-token"),
            )
            .unwrap();
        assert_eq!(denied["error"]["code"], -32006);
        assert_eq!(denied["error"]["data"]["status"], "revoked");
        let _ = thread;
        drop(dir);
    }
}

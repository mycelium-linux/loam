//! Native Loam/MCP client for the canonical Geode connector broker.
//!
//! The broker performs the provider call. This module only sends the typed
//! context (issuer/subject/principal/tenant/project, explicit grants, current
//! consent) and projects the broker's consent-filtered tool catalog over MCP.
//! No provider token crosses this boundary.

use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

const MAX_RESPONSE_BYTES: u64 = 1024 * 1024;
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

    pub fn status(&self, context: &Value) -> Result<BrokerReply, ConnectorClientError> {
        self.request(json!({"op": "connector_status", "context": context}))
    }

    pub fn list(&self, context: &Value) -> Result<BrokerReply, ConnectorClientError> {
        self.request(json!({"op": "connector_list", "context": context}))
    }

    pub fn invoke(
        &self,
        context: &Value,
        provider: &str,
        operation: &str,
        arguments: &Value,
        idempotency_key: Option<&str>,
    ) -> Result<BrokerReply, ConnectorClientError> {
        let mut body = json!({
            "op": "connector_invoke",
            "context": context,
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

/// Minimal JSON-RPC MCP surface over the connector broker.
pub struct ConnectorMcp {
    client: GeodeConnectorClient,
    context: Value,
}

impl ConnectorMcp {
    pub fn new(client: GeodeConnectorClient, context: Value) -> Self {
        Self { client, context }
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

    fn list_tools(&self) -> Result<Vec<Value>, ConnectorClientError> {
        let reply = self.client.list(&self.context)?;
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

    fn call_tool(&self, params: &Value) -> Result<Value, ConnectorClientError> {
        let name =
            params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| ConnectorClientError {
                    status: Some("missing".into()),
                    message: "tool name is required".into(),
                })?;
        let reply = self.client.list(&self.context)?;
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
        let reply = self.client.invoke(
            &self.context,
            provider,
            operation,
            &arguments,
            idempotency_key,
        )?;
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

    /// Handle one JSON-RPC request. Returns `None` for notifications.
    pub fn handle_jsonrpc(&self, request: &Value) -> Option<Value> {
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
            "tools/list" => match self.list_tools() {
                Ok(tools) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"tools": tools}
                }),
                Err(error) => Self::error_response(id, error.status, error.message),
            },
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                match self.call_tool(&params) {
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

/// Run the stdio MCP loop for the connector broker.
pub fn serve_stdio(client: GeodeConnectorClient, context: Value) -> anyhow::Result<()> {
    let mcp = ConnectorMcp::new(client, context);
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
        if let Some(response) = mcp.handle_jsonrpc(&request) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;
    use std::sync::{Arc, Mutex};

    fn fake_broker(reply: Value) -> (tempfile::TempDir, PathBuf, std::thread::JoinHandle<()>) {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("geode.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(stream) = stream else { continue };
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                seen.lock().unwrap().push(request);
                let mut stream = stream;
                let body = format!("{}\n", reply);
                let _ = stream.write_all(body.as_bytes());
            }
        });
        (dir, socket, thread)
    }

    #[test]
    fn maps_broker_tool_to_mcp_and_never_returns_token() {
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
        // Broker is called twice per tools/call (discovery then invoke), so use
        // a tiny stateful listener.
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("geode.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                let request: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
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
        let context = json!({
            "issuer":"https://idp.example.test",
            "subject":"subject-a",
            "principal":"alice@example.test",
            "tenant":"tenant-a",
            "scopes":["mcp:read"],
            "grants":[{"provider":"github","kind":"personal","owner_kind":"user","owner_id":"alice@example.test"}],
            "consent":[{"resource":"connectors","operations":["*"],"revision":1}]
        });
        let mcp = ConnectorMcp::new(client, context);
        let list = mcp
            .handle_jsonrpc(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}))
            .unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "github_identity");
        assert_eq!(
            list["result"]["tools"][0]["annotations"]["readOnlyHint"],
            true
        );
        let call = mcp
            .handle_jsonrpc(&json!({
                "jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"github_identity","arguments":{}}
            }))
            .unwrap();
        assert_eq!(
            call["result"]["structuredContent"]["data"]["login"],
            "fixture"
        );
        assert!(!call.to_string().contains("access_token"));
        let _ = thread;
    }

    #[test]
    fn typed_denial_status_is_preserved_in_mcp_error() {
        let (dir, socket, thread) = fake_broker(json!({
            "ok": false,
            "status": "revoked",
            "error": "connector status revoked: revoked"
        }));
        let mcp = ConnectorMcp::new(
            GeodeConnectorClient::new(&socket),
            json!({"issuer":"i","subject":"s","principal":"p","tenant":"t"}),
        );
        let response = mcp
            .handle_jsonrpc(&json!({"jsonrpc":"2.0","id":7,"method":"tools/list","params":{}}))
            .unwrap();
        assert_eq!(response["error"]["code"], -32006);
        assert_eq!(response["error"]["data"]["status"], "revoked");
        let _ = thread;
        drop(dir);
    }
}

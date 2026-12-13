//! The sidecar's two request surfaces: line-delimited IPC and an optional
//! bounded TCP control listener used by anycast discovery.
//!
//! Both surfaces dispatch the same closed vocabulary. An application error is
//! returned as an `ok` payload containing a typed `error` object so the wasm
//! adapter can preserve `stale-epoch`, `not-found`, and `conflict` instead of
//! collapsing them into the four transport-level IPC errors.

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

use serde_json::{Value, json};

use crate::{
    manager::LiveMedia,
    protocol::{
        DiscoverRequest, EpochRequest, HealthRequest, LiveMediaError, StartRequest, StatusRequest,
    },
};

pub const MAX_CONTROL_LINE: usize = 4 * 1024 * 1024;

pub fn dispatch(
    manager: &mut LiveMedia,
    method: &str,
    payload: Value,
) -> Result<Value, LiveMediaError> {
    match method {
        "start" => {
            let request: StartRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("start payload: {error}")))?;
            serde_json::to_value(manager.start(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "status" => {
            let request: StatusRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("status payload: {error}")))?;
            serde_json::to_value(manager.status(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "attach" => {
            let request: EpochRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("attach payload: {error}")))?;
            serde_json::to_value(manager.attach(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "stop" => {
            let request: EpochRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("stop payload: {error}")))?;
            serde_json::to_value(manager.stop(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "reconnect" => {
            let request: EpochRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("reconnect payload: {error}")))?;
            serde_json::to_value(manager.reconnect(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "discover" => {
            let request: DiscoverRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("discover payload: {error}")))?;
            serde_json::to_value(manager.discover(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "health" => {
            let request: HealthRequest = serde_json::from_value(payload)
                .map_err(|error| LiveMediaError::invalid(format!("health payload: {error}")))?;
            serde_json::to_value(manager.health(request)?).map_err(|error| {
                LiveMediaError::new(crate::protocol::ErrorCode::Io, error.to_string())
            })
        }
        "shutdown" => {
            manager.shutdown()?;
            Ok(json!({"state": "stopped"}))
        }
        _ => Err(LiveMediaError::new(
            crate::protocol::ErrorCode::Unsupported,
            format!("unknown live-media method {method:?}"),
        )),
    }
}

pub fn response(result: Result<Value, LiveMediaError>) -> Value {
    match result {
        Ok(payload) => json!({"ok": true, "payload": payload}),
        Err(error) => json!({
            "ok": true,
            "payload": {
                "error": {
                    "code": error.code.as_str(),
                    "message": error.message,
                }
            }
        }),
    }
}

pub fn handle_line(manager: &Arc<Mutex<LiveMedia>>, line: &[u8]) -> Value {
    if line.len() > MAX_CONTROL_LINE {
        return response(Err(LiveMediaError::invalid("control line is too large")));
    }
    let request: Value = match serde_json::from_slice(line) {
        Ok(request) => request,
        Err(error) => {
            return response(Err(LiveMediaError::invalid(format!(
                "control request is not JSON: {error}"
            ))));
        }
    };
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let payload = request.get("payload").cloned().unwrap_or(Value::Null);
    let mut manager = match manager.lock() {
        Ok(manager) => manager,
        Err(_) => {
            return response(Err(LiveMediaError::unavailable(
                "live-media manager lock is poisoned",
            )));
        }
    };
    response(dispatch(&mut manager, method, payload))
}

/// Serve one bounded request per line until the listener is closed.
pub fn serve(listener: TcpListener, manager: Arc<Mutex<LiveMedia>>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let manager = manager.clone();
        thread::spawn(move || {
            let _ = serve_connection(stream, manager);
        });
    }
}

fn serve_connection(stream: TcpStream, manager: Arc<Mutex<LiveMedia>>) -> std::io::Result<()> {
    let read = stream.try_clone()?;
    let mut reader = BufReader::new(read);
    let mut writer = stream;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.len() > MAX_CONTROL_LINE {
            let reply = response(Err(LiveMediaError::invalid("control line is too large")));
            writeln!(writer, "{reply}")?;
            writer.flush()?;
            continue;
        }
        let reply = handle_line(&manager, &line);
        writeln!(writer, "{reply}")?;
        writer.flush()?;
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::protocol::ErrorCode;

    #[test]
    fn typed_errors_survive_the_ipc_envelope() {
        let reply = response(Err(LiveMediaError::new(
            ErrorCode::StaleEpoch,
            "stale epoch: expected 1, current 2",
        )));
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["payload"]["error"]["code"], "stale-epoch");
    }
}

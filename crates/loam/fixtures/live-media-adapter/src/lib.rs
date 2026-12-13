//! Wasm adapter for the `soil:live-media` plugin.
//!
//! The adapter is deliberately thin: every call becomes one bounded IPC
//! request to the native sidecar. It does not know a child pid, a pipeline, a
//! lease file, or an anycast endpoint. Typed sidecar errors are preserved.

wit_bindgen::generate!({
    path: "wit",
    world: "plugin",
    generate_all,
});

use serde_json::{Value, json};

use crate::exports::soil::live_media::control::{
    Attachment, Discovery, Error, Guest, MediaSession, StartRequest,
};
use crate::loam::plugin::ipc;

struct Component;

fn ipc_error(error: ipc::Error) -> Error {
    match error {
        ipc::Error::Denied => Error::Denied,
        ipc::Error::Unavailable => Error::Unavailable,
        ipc::Error::Invalid => Error::Invalid,
        ipc::Error::Io => Error::Io,
    }
}

fn typed_error(code: &str) -> Error {
    match code {
        "denied" => Error::Denied,
        "invalid" => Error::Invalid,
        "unavailable" => Error::Unavailable,
        "io" => Error::Io,
        "conflict" => Error::Conflict,
        "stale-epoch" => Error::StaleEpoch,
        "not-found" => Error::NotFound,
        "unsupported" => Error::Unsupported,
        _ => Error::Unavailable,
    }
}

fn call(method: &str, payload: Value) -> Result<Value, Error> {
    let request = serde_json::to_vec(&payload).map_err(|_| Error::Invalid)?;
    let reply = ipc::request(method, &request).map_err(ipc_error)?;
    let value: Value = serde_json::from_slice(&reply).map_err(|_| Error::Invalid)?;
    if let Some(error) = value.get("error") {
        return Err(typed_error(
            error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ));
    }
    Ok(value)
}

fn session_from_json(value: &Value) -> Result<MediaSession, Error> {
    Ok(MediaSession {
        session_id: string(value, "session_id")?,
        epoch: number(value, "epoch")?,
        state: string(value, "state")?,
        node_id: string(value, "node_id")?,
        stream_id: string(value, "stream_id")?,
        source_id: string(value, "source_id")?,
        media_endpoint: string(value, "media_endpoint")?,
        control_endpoint: string(value, "control_endpoint")?,
        descriptor_json: string(value, "descriptor_json")?,
        lease_expires_at_unix_ms: number(value, "lease_expires_at_unix_ms")?,
        error: value
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

fn string(value: &Value, field: &str) -> Result<String, Error> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(Error::Invalid)
}

fn number(value: &Value, field: &str) -> Result<u64, Error> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or(Error::Invalid)
}

impl Guest for Component {
    fn start(request: StartRequest) -> Result<MediaSession, Error> {
        let value = call(
            "start",
            json!({
                "stream_id": request.stream_id,
                "source_id": request.source_id,
                "display_name": request.display_name,
                "zone": request.zone,
                "width": request.width,
                "height": request.height,
                "fps": request.fps,
                "bitrate_kbps": request.bitrate_kbps,
                "ttl_secs": request.ttl_secs,
            }),
        )?;
        session_from_json(&value)
    }

    fn status(session_id: String) -> Result<MediaSession, Error> {
        session_from_json(&call("status", json!({"session_id": session_id}))?)
    }

    fn attach(session_id: String, epoch: u64) -> Result<Attachment, Error> {
        let value = call("attach", json!({"session_id": session_id, "epoch": epoch}))?;
        Ok(Attachment {
            session_id: string(&value, "session_id")?,
            epoch: number(&value, "epoch")?,
            media_endpoint: string(&value, "media_endpoint")?,
            descriptor_json: string(&value, "descriptor_json")?,
            affinity: string(&value, "affinity")?,
        })
    }

    fn stop(session_id: String, epoch: u64) -> Result<MediaSession, Error> {
        session_from_json(&call(
            "stop",
            json!({"session_id": session_id, "epoch": epoch}),
        )?)
    }

    fn reconnect(session_id: String, epoch: u64) -> Result<MediaSession, Error> {
        session_from_json(&call(
            "reconnect",
            json!({"session_id": session_id, "epoch": epoch}),
        )?)
    }

    fn discover(name: String, session_id: Option<String>) -> Result<Discovery, Error> {
        let value = call("discover", json!({"name": name, "session_id": session_id}))?;
        let candidates = value
            .get("candidates")
            .and_then(Value::as_array)
            .ok_or(Error::Invalid)?
            .iter()
            .map(session_from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let selected = value
            .get("selected")
            .filter(|value| !value.is_null())
            .map(session_from_json)
            .transpose()?;
        Ok(Discovery {
            selected,
            candidates,
        })
    }

    fn health(session_id: Option<String>) -> Result<Vec<MediaSession>, Error> {
        let value = call("health", json!({"session_id": session_id}))?;
        value
            .as_array()
            .ok_or(Error::Invalid)?
            .iter()
            .map(session_from_json)
            .collect()
    }
}

export!(Component);

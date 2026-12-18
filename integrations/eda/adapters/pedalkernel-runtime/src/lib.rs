//! fungos:pedalkernel-control/runtime adapter — typed WIT over the Studio control socket sidecar.

wit_bindgen::generate!({ path: "wit", world: "plugin", generate_all });

use crate::exports::fungos::pedalkernel_control::runtime::*;
use crate::fungos::pedalkernel_control::types::{Error, PluginRole};
use loam::plugin::ipc;
use serde_json::{Value, json};

struct Component;

fn map_domain(kind: &str) -> Error {
    match kind {
        "denied" => Error::Denied, "not-found" => Error::NotFound, "unavailable" => Error::Unavailable,
        "conflict" => Error::Conflict, "unsupported" => Error::Unsupported, "io" => Error::Io, _ => Error::Invalid,
    }
}
fn map_ipc(e: ipc::Error) -> Error {
    match e { ipc::Error::Denied => Error::Denied, ipc::Error::Invalid => Error::Invalid, ipc::Error::Io => Error::Io, ipc::Error::Unavailable => Error::Unavailable }
}
fn call(method: &str, payload: Value) -> Result<Value, Error> {
    let bytes = ipc::request(method, payload.to_string().as_bytes()).map_err(map_ipc)?;
    let response: Value = serde_json::from_slice(&bytes).map_err(|_| Error::Io)?;
    if response.get("status").and_then(Value::as_str) == Some("error") {
        return Err(map_domain(response.get("error").and_then(Value::as_str).unwrap_or("invalid")));
    }
    Ok(response.get("value").cloned().unwrap_or(Value::Null))
}
fn text(v: &Value, key: &str) -> String { v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned() }
fn opt_text(v: &Value, key: &str) -> Option<String> { v.get(key).and_then(Value::as_str).map(str::to_owned) }
fn boolean(v: &Value, key: &str) -> bool { v.get(key).and_then(Value::as_bool).unwrap_or(false) }
fn uint(v: &Value, key: &str) -> u32 { v.get(key).and_then(Value::as_u64).unwrap_or(0) as u32 }
fn role_name(r: &PluginRole) -> &'static str { match r { PluginRole::Instrument => "instrument", PluginRole::Effect => "effect" } }
fn plugin(v: &Value) -> Plugin {
    Plugin { name: text(v,"name"), vendor: text(v,"vendor"), version: text(v,"version"), category: text(v,"category"),
        class_id: text(v,"class-id"), audio_inputs: uint(v,"audio-inputs"), audio_outputs: uint(v,"audio-outputs"),
        has_midi_input: boolean(v,"has-midi-input"), has_midi_output: boolean(v,"has-midi-output"), has_gui: boolean(v,"has-gui") }
}
fn parameter(v: &Value) -> Parameter {
    Parameter { id: uint(v,"id"), name: text(v,"name"), normalized: v.get("normalized").and_then(Value::as_f64).unwrap_or(0.0),
        default_normalized: v.get("default-normalized").and_then(Value::as_f64).unwrap_or(0.0), unit: text(v,"unit"),
        step_count: v.get("step-count").and_then(Value::as_i64).unwrap_or(0) as i32,
        can_automate: boolean(v,"can-automate"), read_only: boolean(v,"read-only"), bypass: boolean(v,"bypass") }
}
fn status_from(v: &Value) -> HostStatus { HostStatus { configured: boolean(v,"configured"), instance: opt_text(v,"instance"), output_gain: v.get("output-gain").and_then(Value::as_f64).unwrap_or(0.0) as f32, output_muted: boolean(v,"output-muted") } }
fn editor(v: &Value) -> Editor { Editor { instance: text(v,"instance"), open: boolean(v,"open"), width: uint(v,"width"), height: uint(v,"height") } }

impl Guest for Component {
    fn discover() -> Result<Vec<Plugin>, Error> {
        let v = call("discover", json!({}))?;
        Ok(v.as_array().map(|a| a.iter().map(plugin).collect()).unwrap_or_default())
    }
    fn status() -> Result<HostStatus, Error> { Ok(status_from(&call("status", json!({}))?)) }
    fn configure(session: Session) -> Result<(), Error> {
        call("configure", json!({"id": session.id, "sample-rate-hz": session.sample_rate_hz, "block-frames": session.block_frames, "input-channels": session.input_channels, "output-channels": session.output_channels}))?;
        Ok(())
    }
    fn load_installed(instance: String, class_id: String, role: PluginRole) -> Result<(), Error> {
        call("load-installed", json!({"instance": instance, "class-id": class_id, "role": role_name(&role)}))?;
        Ok(())
    }
    fn parameters(instance: String) -> Result<Vec<Parameter>, Error> {
        let v = call("parameters", json!({"instance": instance}))?;
        Ok(v.as_array().map(|a| a.iter().map(parameter).collect()).unwrap_or_default())
    }
    fn set_parameter(instance: String, parameter_id: u32, normalized: f64, sample_offset: u32) -> Result<(), Error> {
        call("set-parameter", json!({"instance": instance, "parameter-id": parameter_id, "normalized": normalized, "sample-offset": sample_offset}))?;
        Ok(())
    }
    fn set_bypass(instance: String, bypassed: bool) -> Result<(), Error> {
        call("set-bypass", json!({"instance": instance, "bypassed": bypassed}))?; Ok(())
    }
    fn set_output_gain(instance: String, gain: f32) -> Result<(), Error> {
        call("set-output-gain", json!({"instance": instance, "gain": gain}))?; Ok(())
    }
    fn set_output_mute(instance: String, muted: bool) -> Result<(), Error> {
        call("set-output-mute", json!({"instance": instance, "muted": muted}))?; Ok(())
    }
    fn open_editor(instance: String) -> Result<Editor, Error> { Ok(editor(&call("open-editor", json!({"instance": instance}))?)) }
    fn close_editor(instance: String) -> Result<Editor, Error> { Ok(editor(&call("close-editor", json!({"instance": instance}))?)) }
    fn unload(instance: String) -> Result<(), Error> { call("unload", json!({"instance": instance}))?; Ok(()) }
    fn stop() -> Result<(), Error> { call("stop", json!({}))?; Ok(()) }
}

export!(Component);

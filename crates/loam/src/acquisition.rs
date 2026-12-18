//! Acquisition manager UI projection and API over the canonical acquisition
//! sidecar. Loam owns no second queue and no second downloader: every read and
//! mutation goes through the installed `dev.fungos.acquisition` provider, whose
//! sidecar owns the durable queue, bounded worker pool and VFS registration.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;
const JOB_LIMIT: u64 = 200;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn state_root() -> PathBuf {
    std::env::var_os("ACQUISITION_STATE_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".local/share/fungos/acquisition")
        })
}

fn vfs_root() -> PathBuf {
    std::env::var_os("ACQUISITION_VFS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| state_root().join("vfs"))
}

fn provider_bin(package: &Path) -> Option<PathBuf> {
    for key in ["ACQUISITION_PROVIDER_BIN", "LOAM_ACQUISITION_SIDECAR"] {
        if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            let path = PathBuf::from(value);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    let installed = package.join("bin").join("acquisition-sidecar");
    installed.is_file().then_some(installed)
}

fn normalize_phase(value: &str) -> String {
    match value {
        "Queued" | "queued" => "queued".into(),
        "FetchingMetadata" | "fetching-metadata" => "fetching-metadata".into(),
        "Downloading" | "downloading" => "downloading".into(),
        "Verifying" | "verifying" => "verifying".into(),
        "Complete" | "complete" => "complete".into(),
        "Paused" | "paused" => "paused".into(),
        "Cancelled" | "cancelled" => "cancelled".into(),
        "Failed" | "failed" => "failed".into(),
        other => other.to_ascii_lowercase(),
    }
}

fn normalize_value(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if let Some(phase) = object.get("phase").and_then(Value::as_str) {
                let normalized = normalize_phase(phase);
                object.insert("phase".into(), json!(normalized));
            }
            if let Some(source_kind) = object.get("source_kind").and_then(Value::as_str) {
                let normalized = match source_kind {
                    "TorrentFile" | "torrent-file" => "torrent-file",
                    "Magnet" | "magnet" => "magnet",
                    _ => source_kind,
                };
                object.insert("source_kind".into(), json!(normalized));
            }
            if let Some(durability) = object.get("durability").and_then(Value::as_str) {
                object.insert("durability".into(), json!(durability.to_ascii_lowercase()));
            }
            for child in object.values_mut() {
                normalize_value(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_value(item);
            }
        }
        _ => {}
    }
}

fn call_provider(package: &Path, method: &str, payload: Value) -> Result<Value, String> {
    let binary = provider_bin(package).ok_or_else(|| {
        "acquisition sidecar is not installed for this Spore (expected bin/acquisition-sidecar)"
            .to_owned()
    })?;
    let mut child = Command::new(&binary)
        .env("ACQUISITION_STATE_ROOT", state_root())
        .env("ACQUISITION_VFS_ROOT", vfs_root())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start {}: {error}", binary.display()))?;
    let request = json!({"method": method, "payload": payload});
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .map_err(|error| format!("acquisition request: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("wait for acquisition sidecar: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "acquisition sidecar exited {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    if output.stdout.len() > 8 * 1024 * 1024 {
        return Err("acquisition sidecar response exceeded 8 MiB".into());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| "acquisition sidecar returned no response".to_owned())?;
    let value: Value = serde_json::from_str(line)
        .map_err(|error| format!("acquisition sidecar returned invalid JSON: {error}"))?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .unwrap_or("acquisition provider refused the operation");
        return Err(message.to_owned());
    }
    let mut payload = value.get("payload").cloned().unwrap_or(Value::Null);
    normalize_value(&mut payload);
    Ok(payload)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn query_value(query: &str, name: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == name {
            return Some(percent_decode(value));
        }
    }
    None
}

fn parse_form(body: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(body);
    let mut fields = Vec::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        fields.push((percent_decode(key), percent_decode(value)));
    }
    fields
}

fn form_to_object(fields: &[(String, String)]) -> serde_json::Map<String, Value> {
    let mut object = serde_json::Map::new();
    for (key, value) in fields {
        if key.ends_with("[]") {
            let key = key.trim_end_matches("[]").to_owned();
            let entry = object.entry(key).or_insert_with(|| json!([]));
            if let Some(array) = entry.as_array_mut() {
                array.push(json!(value));
            }
        } else {
            object.insert(key.clone(), json!(value));
        }
    }
    object
}

fn profile_catalog() -> Value {
    let config_path = std::env::var_os("ACQUISITION_VPN_CONFIG")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let (vpn_available, vpn_reason, vpn_profiles) = match config_path {
        None => (
            false,
            "ACQUISITION_VPN_CONFIG is not configured; VPN profile fails closed".to_owned(),
            Vec::new(),
        ),
        Some(path) => match fungos_torrent::vpn::load_provider_config(&path) {
            Ok(config) => (
                true,
                "Configured host VPN provider; jobs require the qualified isolated namespace wrapper".to_owned(),
                config
                    .profiles
                    .iter()
                    .map(|profile| {
                        json!({
                            "id": profile.id,
                            "label": profile.label,
                            "backend": format!("{:?}", profile.backend).to_lowercase(),
                            "proxy": format!("{:?}", profile.backend).to_lowercase(),
                            "qualification_required": true,
                        })
                    })
                    .collect::<Vec<_>>(),
            ),
            Err(error) => (
                false,
                format!("VPN profile configuration refused: {error}"),
                Vec::new(),
            ),
        },
    };
    json!({
        "direct": {
            "id": "direct",
            "label": "Direct",
            "available": true,
            "detail": "Host route; no tunnel binding.",
            "requires": [],
        },
        "protected": {
            "id": "protected",
            "label": "Protected tunnel",
            "available": true,
            "detail": "Requires an explicit up tunnel interface and bind address. Missing or moved tunnel fails closed; no direct fallback.",
            "requires": ["protected_interface", "protected_bind_address"],
        },
        "vpn": {
            "id": "vpn",
            "label": "Managed VPN",
            "available": vpn_available,
            "detail": vpn_reason,
            "requires": ["vpn_profile"],
            "profiles": vpn_profiles,
        },
    })
}

pub fn projection(package: &Path, query: &str, selected_hint: Option<&str>) -> Value {
    let profiles = profile_catalog();
    let sidecar_available = provider_bin(package).is_some();
    let search = query_value(query, "q").unwrap_or_default();
    let status_filter = query_value(query, "status").unwrap_or_default();
    let selected_id = selected_hint
        .map(str::to_owned)
        .filter(|value| safe_job_id(value))
        .or_else(|| query_value(query, "selected"))
        .or_else(|| query_value(query, "job"));
    let notice = query_value(query, "notice");
    let query_error = query_value(query, "error");
    let mut projection_error = query_error.clone();
    let mut jobs = Vec::new();
    let mut provider_payload = None;
    if sidecar_available {
        match call_provider(package, "list", json!({"limit": JOB_LIMIT})) {
            Ok(payload) => {
                jobs = payload
                    .get("jobs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                provider_payload = Some(payload);
            }
            Err(error) => {
                if projection_error.is_none() {
                    projection_error = Some(error);
                }
            }
        }
    } else if projection_error.is_none() {
        projection_error = Some(
            "Acquisition sidecar is not installed/configured for this Spore; no live queue can be shown."
                .into(),
        );
    }
    if !search.trim().is_empty() {
        let needle = search.trim().to_lowercase();
        jobs.retain(|job| {
            ["id", "name", "info_hash", "phase", "detail"]
                .iter()
                .filter_map(|key| job.get(*key).and_then(Value::as_str))
                .any(|value| value.to_lowercase().contains(&needle))
        });
    }
    if !status_filter.trim().is_empty() {
        jobs.retain(|job| job.get("phase").and_then(Value::as_str) == Some(status_filter.as_str()));
    }
    let selected = selected_id.as_ref().and_then(|id| {
        jobs.iter()
            .find(|job| job.get("id").and_then(Value::as_str) == Some(id.as_str()))
            .cloned()
            .or_else(|| {
                call_provider(package, "status", json!({"id": id}))
                    .ok()
                    .filter(|value| value.is_object())
            })
    });
    let summary = json!({
        "jobs": jobs.len(),
        "queued": jobs.iter().filter(|job| job.get("phase").and_then(Value::as_str) == Some("queued")).count(),
        "active": jobs.iter().filter(|job| matches!(job.get("phase").and_then(Value::as_str), Some("fetching-metadata" | "downloading" | "verifying"))).count(),
        "paused": jobs.iter().filter(|job| job.get("phase").and_then(Value::as_str) == Some("paused")).count(),
        "complete": jobs.iter().filter(|job| job.get("phase").and_then(Value::as_str) == Some("complete")).count(),
        "failed": jobs.iter().filter(|job| job.get("phase").and_then(Value::as_str) == Some("failed")).count(),
    });
    json!({
        "schema": "fungos.acquisition.ui.v1",
        "generated_at_ms": now_ms(),
        "provider": "dev.fungos.acquisition",
        "sidecar_available": sidecar_available,
        "profiles": profiles,
        "jobs": jobs,
        "total": provider_payload.as_ref().and_then(|payload| payload.get("total")).cloned().unwrap_or(json!(jobs.len())),
        "summary": summary,
        "query": search,
        "status_filter": status_filter,
        "selected_id": selected_id,
        "selected": selected,
        "notice": notice,
        "error": projection_error,
        "privacy": {
            "host_paths_exposed": false,
            "credentials_exposed": false,
            "automatic_fetch_on_drop_or_paste": false,
        },
        "ui": {
            "surface": "acquisition",
            "template": "web/acquisition.soil",
            "explicit_action_required": true,
        },
    })
}

fn safe_job_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn string_field(object: &serde_json::Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn truthy_field(object: &serde_json::Map<String, Value>, key: &str) -> bool {
    match object.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        _ => false,
    }
}

fn validate_profile_fields(object: &serde_json::Map<String, Value>) -> Result<(), String> {
    let profile = string_field(object, "profile");
    match profile.as_str() {
        "direct" => {}
        "protected" => {
            let interface = string_field(object, "protected_interface");
            let bind = string_field(object, "protected_bind_address");
            if interface.is_empty() || bind.is_empty() {
                return Err(
                    "Protected profile requires an explicit tunnel interface and bind address"
                        .into(),
                );
            }
            if bind.parse::<std::net::IpAddr>().is_err() {
                return Err("Protected bind address must be a literal IP address".into());
            }
            if !interface
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return Err("Protected tunnel interface name is invalid".into());
            }
        }
        "vpn" => {
            let vpn_profile = string_field(object, "vpn_profile");
            if vpn_profile.is_empty() {
                return Err("VPN profile requires an explicit vpn_profile id".into());
            }
            let profiles = profile_catalog();
            let vpn = profiles.get("vpn").cloned().unwrap_or(Value::Null);
            if vpn.get("available").and_then(Value::as_bool) != Some(true) {
                let reason = vpn
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("VPN profile is unavailable");
                return Err(format!("VPN profile refused: {reason}"));
            }
            let known = vpn
                .get("profiles")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("id").and_then(Value::as_str) == Some(vpn_profile.as_str())
                    })
                });
            if !known {
                return Err(format!(
                    "VPN profile {vpn_profile:?} is not configured; no direct fallback"
                ));
            }
        }
        "" => return Err("Network profile is required (direct, protected, or vpn)".into()),
        other => return Err(format!("Unknown network profile {other:?}")),
    }
    Ok(())
}

fn stage_torrent(package: &Path, encoded: &str) -> Result<String, String> {
    let encoded = encoded
        .split_once(',')
        .filter(|(prefix, _)| prefix.starts_with("data:"))
        .map(|(_, rest)| rest)
        .unwrap_or(encoded);
    if encoded.len() > MAX_TORRENT_BYTES * 2 {
        return Err(format!(
            ".torrent exceeds the {} byte cap",
            MAX_TORRENT_BYTES
        ));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| "Dropped .torrent is not valid base64 data".to_owned())?;
    if bytes.is_empty() {
        return Err("Dropped .torrent is empty".into());
    }
    if bytes.len() > MAX_TORRENT_BYTES {
        return Err(format!(
            ".torrent exceeds the {} byte cap",
            MAX_TORRENT_BYTES
        ));
    }
    // Parse before staging so malformed input never creates a VFS artifact.
    fungos_torrent::parse_torrent(&bytes).map_err(|error| format!("Invalid .torrent: {error}"))?;
    let root = vfs_root().join("uploads");
    fs::create_dir_all(&root)
        .map_err(|error| format!("create acquisition VFS uploads: {error}"))?;
    let digest = Sha256::digest(&bytes);
    let name = format!(
        "{}.torrent",
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let relative = format!("uploads/{name}");
    let target = root.join(&name);
    if !target.is_file() {
        let temp = root.join(format!(".{name}.{}.tmp", std::process::id()));
        fs::write(&temp, &bytes).map_err(|error| format!("stage .torrent: {error}"))?;
        fs::rename(&temp, &target).map_err(|error| format!("publish staged .torrent: {error}"))?;
    }
    let _ = package;
    Ok(relative)
}

fn build_add_request(
    method: &str,
    mut object: serde_json::Map<String, Value>,
    require_confirm: bool,
) -> Result<(String, Value), String> {
    if require_confirm && !truthy_field(&object, "confirm") {
        return Err("Explicit confirmation is required before adding an acquisition".into());
    }
    validate_profile_fields(&object)?;
    let durability = string_field(&object, "durability").to_ascii_lowercase();
    if !matches!(durability.as_str(), "d0" | "d1" | "d2" | "d3" | "d4") {
        return Err("Durability must be one of D0, D1, D2, D3, D4".into());
    }
    object.insert("durability".into(), json!(durability));
    let mut payload = serde_json::Map::new();
    for key in [
        "profile",
        "durability",
        "vpn_profile",
        "output_path",
        "media_type",
        "license",
        "expected_content_id",
        "source_health",
        "max_peers",
        "independent_sources",
        "seeders",
    ] {
        if let Some(value) = object.get(key) {
            if value.as_str().is_some_and(|text| text.trim().is_empty()) {
                continue;
            }
            payload.insert(key.into(), value.clone());
        }
    }
    if string_field(&object, "profile") == "protected" {
        let label = string_field(&object, "protected_label");
        let label = if label.is_empty() {
            "protected".to_owned()
        } else {
            label
        };
        payload.insert(
            "protected_transport".into(),
            json!({
                "interface": string_field(&object, "protected_interface"),
                "bind_address": string_field(&object, "protected_bind_address"),
                "label": label,
            }),
        );
    }
    for list_key in ["trackers", "peers"] {
        let value = object.get(list_key).cloned().unwrap_or(Value::Null);
        let items: Vec<Value> = match value {
            Value::Array(items) => items,
            Value::String(text) => text
                .split(['\n', ',', ' '])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(|part| json!(part))
                .collect(),
            _ => Vec::new(),
        };
        if !items.is_empty() {
            payload.insert(list_key.into(), json!(items));
        }
    }
    let inline = string_field(&object, "torrent_base64");
    let staged = string_field(&object, "torrent_vfs_path");
    let method = if method == "add_torrent" || !inline.is_empty() || !staged.is_empty() {
        if !inline.is_empty() && !staged.is_empty() {
            return Err("Provide either .torrent bytes or a VFS path, not both".into());
        }
        let path = if !inline.is_empty() {
            stage_torrent(Path::new("."), &inline)?
        } else {
            let path = staged;
            if path.starts_with('/')
                || path.contains('\\')
                || path
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                return Err("torrent_vfs_path must be a safe VFS-relative path".into());
            }
            path
        };
        payload.insert("torrent_vfs_path".into(), json!(path));
        "add_torrent".to_owned()
    } else {
        let magnet = string_field(&object, "magnet_uri");
        if !magnet.starts_with("magnet:?") {
            return Err("Enter a valid magnet:? URI or choose a .torrent file".into());
        }
        payload.insert("magnet_uri".into(), json!(magnet));
        "add".to_owned()
    };
    Ok((method, Value::Object(payload)))
}

fn add_from_object(
    package: &Path,
    requested_method: &str,
    object: serde_json::Map<String, Value>,
    require_confirm: bool,
) -> Result<Value, String> {
    let (method, payload) = build_add_request(requested_method, object, require_confirm)?;
    call_provider(package, &method, payload)
}

fn control(package: &Path, id: &str, action: &str) -> Result<Value, String> {
    if !safe_job_id(id) {
        return Err("Invalid acquisition job id".into());
    }
    let method = match action {
        "pause" => "pause",
        "resume" => "resume",
        "cancel" => "cancel",
        other => return Err(format!("Unknown acquisition action {other:?}")),
    };
    call_provider(package, method, json!({"id": id}))
}

pub fn api(
    package: &Path,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    content_type: &str,
) -> (u16, Value) {
    let is_json = content_type.contains("application/json");
    let json_object = || -> Result<serde_json::Map<String, Value>, String> {
        if body.is_empty() {
            return Ok(serde_json::Map::new());
        }
        if is_json {
            serde_json::from_slice::<Value>(body)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .ok_or_else(|| "Request body must be a JSON object".to_owned())
        } else {
            Ok(form_to_object(&parse_form(body)))
        }
    };
    let result = (|| -> Result<Value, String> {
        match (method, path) {
            ("GET", "/api/acquisition/jobs") => Ok(projection(package, query, None)),
            ("GET", "/api/acquisition/profiles") => Ok(json!({
                "schema": "fungos.acquisition.profiles.v1",
                "profiles": profile_catalog(),
            })),
            ("GET", "/api/acquisition/status") => {
                let id = query_value(query, "id").unwrap_or_default();
                if !safe_job_id(&id) {
                    return Err("id query parameter is required".into());
                }
                call_provider(package, "status", json!({"id": id}))
            }
            ("POST", "/api/acquisition/add") => {
                add_from_object(package, "add", json_object()?, false)
            }
            ("POST", "/api/acquisition/add_torrent") => {
                add_from_object(package, "add_torrent", json_object()?, false)
            }
            ("POST", "/api/acquisition/start_pending") => {
                call_provider(package, "start_pending", json!({}))
            }
            ("POST", path) if path.starts_with("/api/acquisition/job/") => {
                let rest = path.trim_start_matches("/api/acquisition/job/");
                let mut parts = rest.split('/');
                let id = parts.next().unwrap_or_default();
                let action = parts.next().unwrap_or_default();
                if parts.next().is_some() {
                    return Err("Invalid acquisition job route".into());
                }
                control(package, id, action)
            }
            _ => Err("Unknown acquisition route".into()),
        }
    })();
    match result {
        Ok(value) => (200, json!({"ok": true, "payload": value})),
        Err(error) => (400, json!({"ok": false, "error": error})),
    }
}

/// Handle a server-rendered Mu form submission without requiring JS.
/// Returns a redirect query string like `notice=...&selected=...` or `error=...`.
pub fn form_action(package: &Path, path: &str, body: &[u8]) -> String {
    let fields = parse_form(body);
    let object = form_to_object(&fields);
    let result = (|| -> Result<(String, Option<String>), String> {
        if path == "/acquisition/add" || path == "/acquisition/torrent" {
            let requested = if path.ends_with("/torrent") {
                "add_torrent"
            } else {
                "add"
            };
            let result = add_from_object(package, requested, object, true)?;
            let id = result
                .get("job_id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let deduped = result
                .get("deduped")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return Ok((
                if deduped {
                    "Already queued; existing job retained".to_owned()
                } else {
                    "Explicitly added; bounded workers started".to_owned()
                },
                id,
            ));
        }
        if path == "/acquisition/start_pending" {
            let _ = call_provider(package, "start_pending", json!({}))?;
            return Ok((
                "Queued jobs drained up to the active-job bound".to_owned(),
                None,
            ));
        }
        if let Some(rest) = path.strip_prefix("/acquisition/job/") {
            let mut parts = rest.split('/');
            let id = parts.next().unwrap_or_default();
            let action = parts.next().unwrap_or_default();
            if parts.next().is_some() {
                return Err("Invalid acquisition job route".into());
            }
            let _ = control(package, id, action)?;
            return Ok((format!("Job {action} accepted"), Some(id.to_owned())));
        }
        Err("Unknown acquisition form route".into())
    })();
    match result {
        Ok((notice, selected)) => {
            let mut query = format!("notice={}", percent_encode(&notice));
            if let Some(id) = selected {
                query.push_str(&format!("&selected={}", percent_encode(&id)));
            }
            query
        }
        Err(error) => format!("error={}", percent_encode(&error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_package(root: &Path, script: &str) -> PathBuf {
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let path = bin.join("acquisition-sidecar");
        fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        root.to_path_buf()
    }

    #[test]
    fn projection_marks_live_empty_queue_and_unavailable_vpn() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "#!/bin/sh\nread line\nprintf '%s\\n' '{\"ok\":true,\"payload\":{\"jobs\":[],\"total\":0,\"limit\":50}}'\n",
        );
        let value = projection(&package, "", None);
        assert_eq!(value["schema"], "fungos.acquisition.ui.v1");
        assert_eq!(value["sidecar_available"], true);
        assert_eq!(value["jobs"].as_array().unwrap().len(), 0);
        assert_eq!(value["profiles"]["vpn"]["available"], false);
        assert_eq!(value["privacy"]["automatic_fetch_on_drop_or_paste"], false);
    }

    #[test]
    fn projection_filters_live_jobs_and_reports_selected() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "#!/bin/sh\nread line\nprintf '%s\\n' '{\"ok\":true,\"payload\":{\"jobs\":[{\"id\":\"aa\",\"name\":\"Fixture A\",\"phase\":\"downloading\",\"info_hash\":\"aa\",\"provenance\":{\"transport_profile\":\"direct\"}},{\"id\":\"bb\",\"name\":\"Fixture B\",\"phase\":\"complete\",\"info_hash\":\"bb\",\"provenance\":{\"transport_profile\":\"direct\"}}],\"total\":2,\"limit\":50}}'\n",
        );
        let value = projection(&package, "q=fixture&status=complete&selected=bb", None);
        assert_eq!(value["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(value["selected"]["id"], "bb");
        assert_eq!(value["summary"]["complete"], 1);
    }

    #[test]
    fn form_add_requires_explicit_confirmation_and_valid_fields() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "#!/bin/sh\nread line\ncat >/dev/null\nprintf '%s\\n' '{\"ok\":true,\"payload\":{\"job_id\":\"fixture\",\"deduped\":false}}'\n",
        );
        let fields = "magnet_uri=magnet%3A%3Fxt%3Durn%3Abtih%3A0123456789012345678901234567890123456789&profile=direct&durability=d1";
        let unconfirmed = form_action(&package, "/acquisition/add", fields.as_bytes());
        assert!(unconfirmed.starts_with("error="), "{unconfirmed}");
        let missing_profile = form_action(
            &package,
            "/acquisition/add",
            format!("{fields}&confirm=1")
                .replace("profile=direct", "profile=vpn")
                .as_bytes(),
        );
        assert!(missing_profile.starts_with("error="), "{missing_profile}");
        let confirmed = form_action(
            &package,
            "/acquisition/add",
            format!("{fields}&confirm=1").as_bytes(),
        );
        assert!(confirmed.starts_with("notice="), "{confirmed}");
        assert!(confirmed.contains("selected=fixture"));
    }

    #[test]
    fn manifest_operations_and_provider_descriptor_register_canonically() {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("acquisition");
        fs::create_dir_all(package.join("mcp")).unwrap();
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::write(package.join("module.wasm"), b"\0asm\x0d\x00\x01\x00").unwrap();
        fs::write(package.join("bin/acquisition-sidecar"), b"#!/bin/sh\n").unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spores/acquisition");
        fs::copy(source.join("spore.toml"), package.join("spore.toml")).unwrap();
        fs::copy(
            source.join("mcp/acquisition.provider.json"),
            package.join("mcp/acquisition.provider.json"),
        )
        .unwrap();
        let manifest = crate::spore::load_source(&package).unwrap();
        manifest.validate().unwrap();
        assert_eq!(manifest.operations.len(), 8);
        assert_eq!(manifest.actions.len(), 8);
        assert!(manifest.assets.contains_key("mcp"));
        let receipt = crate::registration::build(
            &package,
            "dev.fungos.acquisition",
            "0.2.0",
            "digest",
            "gen",
            true,
        )
        .unwrap();
        assert_eq!(receipt.actions.len(), 8);
        assert_eq!(receipt.operations.len(), 8);
        let provider = receipt.provider.expect("provider registration");
        assert_eq!(provider.command, "bin/acquisition-sidecar");
        assert!(provider.allow_unsigned_dev);
        let tool_names: Vec<&str> = provider
            .mcp_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(tool_names.contains(&"acquisition_add"));
        assert!(tool_names.contains(&"acquisition_add_torrent"));
        assert!(tool_names.contains(&"acquisition_start_pending"));
    }

    #[test]
    fn api_control_routes_delegate_to_the_canonical_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "#!/bin/sh\nread line\ncase \"$line\" in *pause*|*resume*|*cancel*) printf '%s\\n' '{\"ok\":true,\"payload\":{\"job_id\":\"fixture\",\"status\":{\"id\":\"fixture\",\"phase\":\"Paused\"}}}' ;; *) printf '%s\\n' '{\"ok\":true,\"payload\":{}}' ;; esac\n",
        );
        for action in ["pause", "resume", "cancel"] {
            let (status, value) = api(
                &package,
                "POST",
                &format!("/api/acquisition/job/fixture/{action}"),
                "",
                b"",
                "application/json",
            );
            assert_eq!(status, 200, "{action}: {value}");
            assert_eq!(
                value["payload"]["status"]["phase"], "paused",
                "{action}: {value}"
            );
        }
        let (status, value) = api(
            &package,
            "POST",
            "/api/acquisition/job/bad%2Fid/pause",
            "",
            b"",
            "application/json",
        );
        assert_eq!(status, 400);
        assert!(
            value["error"]
                .as_str()
                .unwrap()
                .contains("Invalid acquisition job id")
        );
    }

    #[test]
    fn api_add_torrent_rejects_unsafe_vfs_reference() {
        let temp = tempfile::tempdir().unwrap();
        let package = fixture_package(
            temp.path(),
            "#!/bin/sh\nread line\nprintf '%s\\n' '{\"ok\":true,\"payload\":{}}'\n",
        );
        let (status, value) = api(
            &package,
            "POST",
            "/api/acquisition/add_torrent",
            "",
            br#"{"profile":"direct","durability":"d1","torrent_vfs_path":"../etc/passwd"}"#,
            "application/json",
        );
        assert_eq!(status, 400);
        assert!(
            value["error"]
                .as_str()
                .unwrap()
                .contains("safe VFS-relative")
        );
    }
}

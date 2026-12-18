//! Read-only projection of the canonical Arcade library for browser and native
//! clients.
//!
//! Three existing sources are joined in the host and nothing is copied into a
//! second registry:
//!
//! * the installed `sunshine-managed` Spore's `canvas.arcade.games.v2` catalog;
//! * the canonical `fpl/avery/library` Records book (Steam metadata imported by
//!   the existing Steam Spore);
//! * the managed Sunshine `fungos.sunshine.session.v1` contracts.
//!
//! Host paths, save roots, launch argv and Steam library locations are stripped
//! here before the projection leaves the host. Artwork is read from the
//! declared VFS prefix when present and otherwise rendered as a deterministic
//! SVG monogram; no second artwork database is created.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::command::RecordsBinding;

const CATALOG_SCHEMA: &str = "canvas.arcade.games.v2";
const SESSION_SCHEMA: &str = "fungos.sunshine.session.v1";
const STEAM_APP_SCHEMA: &str = "mycelium.library/steam_app@1";
const GAME_MANIFEST_SCHEMA: &str = "mycelium.library/canvas_game_manifest@1";

#[derive(Debug, Clone, Default)]
pub struct Sources {
    pub records: Option<RecordsBinding>,
    pub session_root: Option<PathBuf>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn safe_u64(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|value| *value >= 0).map(|v| v as u64))
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .unwrap_or(0)
}

fn catalog_at(package: &Path) -> Option<(PathBuf, Value, String)> {
    let catalog_path = package.join("resources/canvas-games.json");
    let bytes = fs::read(&catalog_path).ok()?;
    let document = serde_json::from_slice::<Value>(&bytes).ok()?;
    if document.get("schema").and_then(Value::as_str) != Some(CATALOG_SCHEMA) {
        return None;
    }
    Some((catalog_path, document, sha256_hex(&bytes)))
}

fn find_catalog(roots: &[PathBuf]) -> Option<(PathBuf, Value, String)> {
    for root in roots {
        if let Some(found) = catalog_at(root) {
            return Some(found);
        }
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let package = entry.path();
            if package.is_dir()
                && let Some(found) = catalog_at(&package)
            {
                return Some(found);
            }
        }
    }
    None
}

fn read_sessions(session_root: Option<&Path>) -> (Vec<Value>, usize, Vec<String>) {
    let Some(root) = session_root else {
        return (Vec::new(), 0, vec!["session root not configured".into()]);
    };
    let Ok(entries) = fs::read_dir(root) else {
        return (Vec::new(), 0, vec!["session root unavailable".into()]);
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut instances = Vec::new();
    let mut errors = Vec::new();
    let mut running = 0usize;
    for dir in dirs {
        let instance = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("instance")
            .to_owned();
        let path = dir.join("session.json");
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(document) = serde_json::from_slice::<Value>(&bytes) else {
            errors.push(format!("{instance}: invalid session contract"));
            continue;
        };
        if document.get("schema").and_then(Value::as_str) != Some(SESSION_SCHEMA) {
            errors.push(format!("{instance}: unsupported session contract"));
            continue;
        }
        let state = document
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        if state == "running" {
            running += 1;
        }
        let host_name = document
            .pointer("/host/name")
            .and_then(Value::as_str)
            .unwrap_or("host")
            .to_owned();
        let capabilities: Vec<String> = document
            .get("capabilities")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        let gpu_lease = document.get("gpu_lease").map(|lease| {
            json!({
                "kind": lease.get("kind").and_then(Value::as_str),
                "exclusive": lease.get("exclusive").and_then(Value::as_bool),
                "ttl_ms": lease.get("ttl_ms").and_then(Value::as_u64),
            })
        });
        let video = document.get("video").map(|video| {
            json!({
                "requested_codec": video.get("requested_codec").and_then(Value::as_str),
                "actual_codec": video.get("actual_codec").and_then(Value::as_str),
                "resolution": video.get("resolution").and_then(Value::as_str),
                "fps": video.get("fps").and_then(Value::as_u64),
                "encoder": video.get("encoder").and_then(Value::as_str),
            })
        });
        let apps: Vec<Value> = document
            .get("apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|app| {
                let command_present = app
                    .get("command")
                    .or_else(|| app.get("detached"))
                    .and_then(Value::as_array)
                    .is_some_and(|parts| !parts.is_empty());
                json!({
                    "name": app.get("name").and_then(Value::as_str),
                    "game_ids": app.get("game_ids").and_then(Value::as_array).cloned().unwrap_or_default(),
                    "controller": app.get("controller").and_then(Value::as_str),
                    "launch_adapter": app.get("launch_adapter").and_then(Value::as_str),
                    "command_present": command_present,
                })
            })
            .collect();
        instances.push(json!({
            "instance": instance,
            "host": host_name,
            "schema": SESSION_SCHEMA,
            "state": state,
            "video": video,
            "capabilities": capabilities,
            "gpu_lease": gpu_lease,
            "apps": apps,
            "updated_at": document.get("updated_at").and_then(Value::as_str),
        }));
    }
    (instances, running, errors)
}

#[cfg(feature = "records")]
fn read_library_records(records: Option<&RecordsBinding>) -> (Vec<Value>, bool, Option<String>) {
    let Some(binding) = records else {
        return (
            Vec::new(),
            false,
            Some("records binding unavailable".into()),
        );
    };
    let mut host = match crate::records_host::RecordsBookHost::open_json(
        &binding.root,
        binding.book.clone(),
        binding.collection.clone(),
    ) {
        Ok(host) => host,
        Err(_) => return (Vec::new(), false, Some("records book unavailable".into())),
    };
    let entries = match host.scan_all(4096) {
        Ok(entries) => entries,
        Err(_) => return (Vec::new(), false, Some("records scan failed".into())),
    };
    let mut items = Vec::new();
    for entry in entries {
        let is_steam = entry.schema == STEAM_APP_SCHEMA;
        let is_manifest = entry.schema == GAME_MANIFEST_SCHEMA;
        if !is_steam && !is_manifest {
            continue;
        }
        let Ok(body) = serde_json::from_slice::<Value>(&entry.body) else {
            continue;
        };
        let entity_tail = entry
            .key
            .id
            .rsplit_once("[\"")
            .and_then(|(_, tail)| tail.strip_suffix("\"]"))
            .unwrap_or_default()
            .to_owned();
        if is_steam {
            let appid = if let Some(appid) = body.get("appid").and_then(Value::as_u64) {
                appid.to_string()
            } else {
                entity_tail
            };
            let title = body
                .get("name")
                .or_else(|| body.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("Untitled library record")
                .to_owned();
            let manifest = body.get("manifest");
            let manifest_bytes = manifest
                .and_then(|value| value.get("bytes"))
                .map(safe_u64)
                .unwrap_or(0);
            let has_manifest = manifest.is_some() && manifest_bytes > 0;
            let id = if appid.is_empty() {
                format!("record-{}", safe_hash_id(&entry.key.id))
            } else {
                format!("steam-{appid}")
            };
            items.push(json!({
                "id": id,
                "kind": "library-record",
                "schema": entry.schema,
                "store": "steam",
                "appid": appid,
                "title": title,
                "platform": body.get("provider_platform").and_then(Value::as_str),
                "license": Value::Null,
                "authorization": Value::Null,
                "app": Value::Null,
                "controller": Value::Null,
                "content_kind": Value::Null,
                "launch_adapter": Value::Null,
                "installed_bytes": body.get("installed_bytes").map(safe_u64),
                "manifest_bytes": manifest_bytes,
                "has_manifest": has_manifest,
                "artwork_url": artwork_url(&id, &title),
                "artwork_source": "generated",
                "launch_readiness": {
                    "state": "record-only",
                    "ready": false,
                    "reasons": ["Steam titles launch through the existing host Steam session; no per-title adapter is mapped in the Arcade catalog"],
                },
            }));
        } else {
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| safe_id(value))
                .map(ToOwned::to_owned)
                .or_else(|| {
                    let tail = entity_tail.as_str();
                    safe_id(tail).then(|| tail.to_owned())
                });
            let Some(id) = id else { continue };
            let title = body
                .get("title")
                .or_else(|| body.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("Untitled library record")
                .to_owned();
            let content = body.get("content").cloned().unwrap_or(Value::Null);
            let manifest = body.get("manifest");
            let manifest_bytes = manifest
                .and_then(|value| value.get("bytes"))
                .map(safe_u64)
                .unwrap_or(0);
            let manifest_cas = body.get("manifest_cas");
            let has_manifest = manifest_cas.is_some_and(|value| !value.is_null())
                || manifest_bytes > 0
                || body.get("provenance").is_some_and(|value| !value.is_null());
            let store = body
                .get("store")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            items.push(json!({
                "id": id,
                "kind": "library-record",
                "schema": entry.schema,
                "store": store,
                "appid": Value::Null,
                "title": title,
                "platform": body.get("platform").and_then(Value::as_str),
                "license": body.get("license").and_then(Value::as_str),
                "authorization": body.get("authorization").and_then(Value::as_str),
                "app": body.get("app").and_then(Value::as_str),
                "controller": body.get("controller").and_then(Value::as_str),
                "content_kind": content.get("kind").and_then(Value::as_str),
                "launch_adapter": content.get("launch_adapter").and_then(Value::as_str),
                "installed_bytes": body.get("installed_bytes").map(safe_u64),
                "manifest_bytes": manifest_bytes,
                "has_manifest": has_manifest,
                "artwork_url": artwork_url(&id, &title),
                "artwork_source": "generated",
                "launch_readiness": {
                    "state": "installed-manifest",
                    "ready": false,
                    "reasons": ["canonical installed-manifest record; launch remains in the existing host session"],
                },
            }));
        }
    }
    items.sort_by(|left, right| {
        left.get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase()
            .cmp(
                &right
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
            )
    });
    (items, true, None)
}

#[cfg(not(feature = "records"))]
fn read_library_records(_records: Option<&RecordsBinding>) -> (Vec<Value>, bool, Option<String>) {
    (
        Vec::new(),
        false,
        Some("records feature is not built".into()),
    )
}

fn safe_hash_id(value: &str) -> String {
    sha256_hex(value.as_bytes())[..12].to_owned()
}

fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value != "."
        && value != ".."
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn artwork_url(id: &str, title: &str) -> String {
    use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
    let encoded = utf8_percent_encode(title, NON_ALPHANUMERIC);
    format!("/api/arcade/artwork/{id}.svg?title={encoded}")
}

fn required_launch_capability(adapter: &str) -> &'static str {
    match adapter {
        "browser" => "launch.browser",
        "wine" => "launch.wine",
        "proton" => "launch.proton",
        _ => "launch.native_linux",
    }
}

fn launch_readiness(game: &Value, sessions: &[Value]) -> (Value, Option<Value>) {
    let id = game.get("id").and_then(Value::as_str).unwrap_or_default();
    let adapter = game
        .get("content_kind")
        .and_then(Value::as_str)
        .map(|kind| match kind {
            "cemu_elf" | "cemu_title" => "cemu",
            "libretro" => "retroarch",
            "disc_image" => "xenia",
            "browser" => "browser",
            "wine" => "wine",
            "proton" => "proton",
            "native_linux" | "standalone" => "native_linux",
            _ => "native_linux",
        })
        .unwrap_or("native_linux")
        .to_owned();
    let adapter = game
        .get("launch_adapter")
        .and_then(Value::as_str)
        .unwrap_or(&adapter)
        .to_owned();
    let required_capability = required_launch_capability(&adapter);
    let authorization = game
        .get("authorization")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let authorization_ready = !authorization.is_empty()
        && !matches!(
            authorization,
            "account-required" | "credentials-required" | "unavailable"
        );
    let mut reasons = Vec::new();
    let mut configured = false;
    let mut running = false;
    let mut capability_ready = false;
    let mut chosen_lease = None;
    for session in sessions {
        let state = session
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let capabilities = session
            .get("capabilities")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let app_configured = session
            .get("apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .any(|app| {
                let matches_id = app
                    .get("game_ids")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|value| value.as_str() == Some(id));
                matches_id && app.get("command_present").and_then(Value::as_bool) == Some(true)
            });
        if app_configured {
            configured = true;
        }
        if state == "running" {
            running = true;
            if app_configured {
                let has_gpu = capabilities
                    .iter()
                    .any(|cap| cap.as_str() == Some("gpu.lease"));
                let has_capability = capabilities
                    .iter()
                    .any(|cap| cap.as_str() == Some(required_capability));
                if has_capability && has_gpu {
                    capability_ready = true;
                    chosen_lease = session.get("gpu_lease").cloned();
                }
            }
        }
    }
    if !configured {
        reasons.push("no managed session app is mapped to this game".to_owned());
    }
    if !running {
        reasons.push("no managed Sunshine session is running".to_owned());
    }
    if running && configured && !capability_ready {
        reasons.push(format!(
            "session capability {required_capability} or gpu.lease is unavailable"
        ));
    }
    if !authorization_ready {
        reasons.push("store authorization is not ready".to_owned());
    }
    let state = if !configured {
        "adapter-missing"
    } else if !running {
        "session-offline"
    } else if !capability_ready {
        "capability-missing"
    } else if !authorization_ready {
        "authorization-required"
    } else {
        "ready"
    };
    let readiness = json!({
        "state": state,
        "ready": state == "ready",
        "session_app_configured": configured,
        "session_running": running,
        "required_capability": required_capability,
        "capability_ready": capability_ready,
        "authorization_ready": authorization_ready,
        "reasons": reasons,
    });
    (readiness, chosen_lease)
}

fn build_games(catalog: Option<&Value>, sessions: &[Value]) -> (Vec<Value>, usize) {
    let Some(catalog) = catalog else {
        return (Vec::new(), 0);
    };
    let mut games = Vec::new();
    let mut ready = 0usize;
    for game in catalog
        .get("games")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = game.get("id").and_then(Value::as_str).unwrap_or_default();
        if !safe_id(id) {
            continue;
        }
        let title = game
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled game")
            .to_owned();
        let content = game.get("content").cloned().unwrap_or(Value::Null);
        let content_kind = content
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("standalone")
            .to_owned();
        let launch_adapter = content
            .get("launch_adapter")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                match content_kind.as_str() {
                    "cemu_elf" | "cemu_title" => "cemu",
                    "libretro" => "retroarch",
                    "disc_image" => "xenia",
                    "browser" => "browser",
                    "wine" => "wine",
                    "proton" => "proton",
                    _ => "native_linux",
                }
                .to_owned()
            });
        let mut clean = json!({
            "id": id,
            "title": title,
            "platform": game.get("platform").and_then(Value::as_str),
            "license": game.get("license").and_then(Value::as_str),
            "store": game.get("store").and_then(Value::as_str).unwrap_or("standalone"),
            "authorization": game.get("authorization").and_then(Value::as_str),
            "app": game.get("app").and_then(Value::as_str),
            "controller": game.get("controller").and_then(Value::as_str).unwrap_or("gamepad"),
            "content_kind": content_kind,
            "launch_adapter": launch_adapter,
            "artwork_url": artwork_url(id, &title),
            "artwork_source": "generated",
        });
        let (readiness, lease) = launch_readiness(&clean, sessions);
        if readiness.get("ready").and_then(Value::as_bool) == Some(true) {
            ready += 1;
        }
        clean["launch_readiness"] = readiness;
        clean["gpu_lease"] = lease.unwrap_or(Value::Null);
        games.push(clean);
    }
    (games, ready)
}

/// Read managed Sunshine app manifests (`apps.json`) from every configured
/// instance directory. Only app names, command-presence and instance labels
/// are returned; launch commands and host paths stay on the host.
pub(crate) fn read_managed_apps_for_lifecycle(session_root: Option<&Path>) -> Vec<Value> {
    read_managed_apps(session_root)
}

fn read_managed_apps(session_root: Option<&Path>) -> Vec<Value> {
    let Some(root) = session_root else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let instance = dir
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("instance")
            .to_owned();
        let Ok(bytes) = fs::read(dir.join("apps.json")) else {
            continue;
        };
        let Ok(document) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        for app in document
            .get("apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(name) = app.get("name").and_then(Value::as_str) else {
                continue;
            };
            let command_present = app
                .get("detached")
                .and_then(Value::as_array)
                .is_some_and(|parts| !parts.is_empty());
            let record = by_name.entry(name.to_owned()).or_insert_with(|| {
                json!({
                    "name": name,
                    "instances": [],
                    "command_present": false,
                })
            });
            if command_present {
                record["command_present"] = json!(true);
            }
            if let Some(instances) = record.get_mut("instances").and_then(Value::as_array_mut)
                && !instances
                    .iter()
                    .any(|value| value.as_str() == Some(instance.as_str()))
            {
                instances.push(json!(instance));
            }
        }
    }
    by_name.into_values().collect()
}

fn strip_parentheticals(value: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    for ch in value.chars() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let trimmed = out
        .trim()
        .trim_matches(|ch: char| matches!(ch, '-' | ':' | '/' | '|'))
        .trim();
    if trimmed.is_empty() {
        value.trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn slug_title_id(value: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in value.to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(ch);
        } else {
            dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

fn managed_non_title_reason(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower == "desktop" {
        return Some("desktop shell, not a game title");
    }
    if lower.contains("controller & keyboard test") {
        return Some("input test fixture, not a game title");
    }
    if lower.contains("launcher") {
        return Some("launcher/login entry, not a game title");
    }
    if lower.contains("login") {
        return Some("login/account entry, not a game title");
    }
    if lower == "steam big picture" {
        return Some("Steam launcher entry, not a game title");
    }
    if lower.starts_with("cemu ") && lower.contains("native linux") {
        return Some("emulator frontend, not a game title");
    }
    if lower.starts_with("xenia canary") {
        return Some("emulator frontend, not a game title");
    }
    None
}

fn provider_for_catalog_game(game: &Value) -> String {
    let id = game.get("id").and_then(Value::as_str).unwrap_or_default();
    if matches!(id, "space-game" | "freedoom" | "2048") {
        return "upstream".into();
    }
    game.get("store")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty() && *value != "standalone")
        .unwrap_or("standalone")
        .to_owned()
}

fn provider_display(provider: &str) -> &str {
    match provider {
        "managed-sunshine" => "managed Sunshine",
        "upstream" => "upstream",
        "steam" => "Steam",
        "itch" => "itch",
        other => other,
    }
}

fn fallback_reason_for(provider: &str, store: &str) -> String {
    if provider == "managed-sunshine" {
        "no verified official artwork source configured for this managed Sunshine/Prism title"
            .into()
    } else if provider == "itch" || store == "itch" {
        "no verified official artwork source configured for this installed itch manifest".into()
    } else {
        format!("no verified official artwork source configured for provider {provider}")
    }
}

fn artwork_for(id: &str, title: &str, provider: &str, manifests: &HashMap<String, Value>) -> Value {
    if let Some(manifest) = manifests.get(id) {
        return crate::arcade_art::project_manifest(id, manifest);
    }
    if crate::arcade_art::can_hydrate(id) {
        return crate::arcade_art::projection(id, title, manifests);
    }
    crate::arcade_art::fallback_projection(id, title, provider, &fallback_reason_for(provider, ""))
}

fn add_unique_string(list: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !list.iter().any(|existing| existing == value) {
        list.push(value.to_owned());
    }
}

#[derive(Clone, Default)]
struct TitleDraft {
    id: String,
    title: String,
    kind: String,
    store: String,
    platform: Option<String>,
    license: Option<String>,
    app: Option<String>,
    authorization: Option<String>,
    controller: Option<String>,
    content_kind: Option<String>,
    launch_adapter: Option<String>,
    appid: Option<String>,
    has_manifest: Option<bool>,
    installed_bytes: Option<u64>,
    record_schema: Option<String>,
    owned: bool,
    installed: bool,
    ready: bool,
    provider: String,
    providers: Vec<String>,
    sources: Vec<String>,
    aliases: Vec<String>,
    record_ids: Vec<String>,
    managed_apps: Vec<String>,
    managed_instances: Vec<String>,
    launch_readiness: Value,
    gpu_lease: Value,
    artwork: Value,
}

impl TitleDraft {
    fn from_catalog_game(game: &Value, sessions: &[Value]) -> Self {
        let id = game
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = game
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("Untitled game")
            .to_owned();
        let store = game
            .get("store")
            .and_then(Value::as_str)
            .unwrap_or("standalone")
            .to_owned();
        let authorization = game
            .get("authorization")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let provider = provider_for_catalog_game(game);
        let readiness = game.get("launch_readiness").cloned().unwrap_or(Value::Null);
        let ready = readiness
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let installed = readiness
            .get("session_app_configured")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let owned = store != "standalone"
            && authorization
                .as_deref()
                .is_some_and(|value| value != "open-license");
        let mut draft = Self {
            id,
            title,
            kind: "catalog-game".into(),
            store,
            platform: game
                .get("platform")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            license: game
                .get("license")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            app: game
                .get("app")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            authorization,
            controller: game
                .get("controller")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            content_kind: game
                .get("content_kind")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            launch_adapter: game
                .get("launch_adapter")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            appid: None,
            has_manifest: None,
            installed_bytes: None,
            record_schema: None,
            owned,
            installed,
            ready,
            provider: provider.clone(),
            providers: Vec::new(),
            sources: vec!["catalog".into()],
            aliases: Vec::new(),
            record_ids: Vec::new(),
            managed_apps: Vec::new(),
            managed_instances: Vec::new(),
            launch_readiness: readiness,
            gpu_lease: game.get("gpu_lease").cloned().unwrap_or(Value::Null),
            artwork: Value::Null,
        };
        draft.add_provider(&provider);
        let _ = sessions;
        draft
    }

    fn from_record(item: &Value) -> Self {
        let is_steam = item.get("schema").and_then(Value::as_str) == Some(STEAM_APP_SCHEMA);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let store = item
            .get("store")
            .and_then(Value::as_str)
            .unwrap_or(if is_steam { "steam" } else { "unknown" })
            .to_owned();
        let installed = item
            .get("has_manifest")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || item
                .get("installed_bytes")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0;
        let mut sources = vec!["canonical-records".to_owned()];
        if is_steam {
            sources.push("installed-steam-library".into());
        } else {
            sources.push("installed-manifest".into());
        }
        let mut draft = Self {
            id: id.clone(),
            title: item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Untitled library record")
                .to_owned(),
            kind: "library-record".into(),
            store: store.clone(),
            platform: item
                .get("platform")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            license: item
                .get("license")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            app: item
                .get("app")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            authorization: item
                .get("authorization")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            controller: item
                .get("controller")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            content_kind: item
                .get("content_kind")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            launch_adapter: item
                .get("launch_adapter")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            appid: item
                .get("appid")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned),
            has_manifest: item.get("has_manifest").and_then(Value::as_bool),
            installed_bytes: item.get("installed_bytes").and_then(Value::as_u64),
            record_schema: item
                .get("schema")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            owned: true,
            installed,
            ready: false,
            provider: store.clone(),
            providers: Vec::new(),
            sources,
            aliases: Vec::new(),
            record_ids: vec![id],
            managed_apps: Vec::new(),
            managed_instances: Vec::new(),
            launch_readiness: item.get("launch_readiness").cloned().unwrap_or(Value::Null),
            gpu_lease: Value::Null,
            artwork: Value::Null,
        };
        draft.add_provider(&store);
        draft
    }

    fn from_managed_app(app: &Value) -> Self {
        let name = app
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Managed app")
            .to_owned();
        let base = strip_parentheticals(&name);
        let lower = base.to_ascii_lowercase();
        let is_minecraft = lower.starts_with("minecraft java ");
        let slug = slug_title_id(&base);
        let id = if is_minecraft {
            format!(
                "minecraft-java-{}",
                slug.trim_start_matches("minecraft-java-")
            )
        } else {
            format!("managed-{slug}")
        };
        let command_present = app
            .get("command_present")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let instances: Vec<String> = app
            .get("instances")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect();
        let mut draft = Self {
            id,
            title: base,
            kind: "managed-app".into(),
            store: if is_minecraft {
                "prism".into()
            } else {
                "standalone".into()
            },
            platform: Some(if is_minecraft {
                "Java / Prism Launcher".into()
            } else {
                "Managed Sunshine app".into()
            }),
            license: Some("NOASSERTION".into()),
            app: Some(name.clone()),
            authorization: Some("installed-managed-app".into()),
            controller: Some(if is_minecraft {
                "keyboard-mouse".into()
            } else {
                "gamepad".into()
            }),
            content_kind: Some("managed_app".into()),
            launch_adapter: Some(if is_minecraft {
                "prism".into()
            } else {
                "managed-app".into()
            }),
            appid: None,
            has_manifest: None,
            installed_bytes: None,
            record_schema: None,
            owned: false,
            installed: command_present,
            ready: false,
            provider: "managed-sunshine".into(),
            providers: Vec::new(),
            sources: vec!["managed-sunshine".into()],
            aliases: Vec::new(),
            record_ids: Vec::new(),
            managed_apps: vec![name],
            managed_instances: instances,
            launch_readiness: json!({
                "state": "managed-app",
                "ready": false,
                "managed_app_configured": true,
                "command_present": command_present,
                "required_capability": "managed-app.prism",
                "capability_ready": false,
                "authorization_ready": true,
                "reasons": ["managed Sunshine app is installed; no canonical game_id is mapped in the running session contract"],
            }),
            gpu_lease: Value::Null,
            artwork: Value::Null,
        };
        draft.add_provider("managed-sunshine");
        draft
    }

    fn add_provider(&mut self, provider: &str) {
        if !provider.is_empty() {
            if self.provider.is_empty() {
                self.provider = provider.to_owned();
            }
            add_unique_string(&mut self.providers, provider);
        }
    }

    fn add_source(&mut self, source: &str) {
        add_unique_string(&mut self.sources, source);
    }

    fn merge_from(&mut self, other: &TitleDraft, dedup: &mut Vec<Value>, reason: &str) {
        if other.id != self.id {
            add_unique_string(&mut self.aliases, &other.id);
            dedup.push(json!({
                "canonical": self.id,
                "alias": other.id,
                "reason": reason,
                "sources": other.sources,
            }));
        }
        for source in &other.sources {
            add_unique_string(&mut self.sources, source);
        }
        for provider in &other.providers {
            self.add_provider(provider);
        }
        for record_id in &other.record_ids {
            add_unique_string(&mut self.record_ids, record_id);
            add_unique_string(&mut self.aliases, record_id);
        }
        for name in &other.managed_apps {
            add_unique_string(&mut self.managed_apps, name);
        }
        for instance in &other.managed_instances {
            add_unique_string(&mut self.managed_instances, instance);
        }
        self.owned |= other.owned;
        self.installed |= other.installed;
        if other.ready && !self.ready {
            self.ready = true;
            self.launch_readiness = other.launch_readiness.clone();
            if !other.gpu_lease.is_null() {
                self.gpu_lease = other.gpu_lease.clone();
            }
        }
        if self.launch_readiness.is_null() {
            self.launch_readiness = other.launch_readiness.clone();
        }
        if self.platform.is_none() {
            self.platform = other.platform.clone();
        }
        if self.license.is_none() {
            self.license = other.license.clone();
        }
        if self.app.is_none() {
            self.app = other.app.clone();
        }
        if self.authorization.is_none() {
            self.authorization = other.authorization.clone();
        }
        if self.controller.is_none() {
            self.controller = other.controller.clone();
        }
        if self.content_kind.is_none() {
            self.content_kind = other.content_kind.clone();
        }
        if self.launch_adapter.is_none() {
            self.launch_adapter = other.launch_adapter.clone();
        }
        if self.appid.is_none() {
            self.appid = other.appid.clone();
        }
        if self.has_manifest.is_none() {
            self.has_manifest = other.has_manifest;
        }
        if self.installed_bytes.is_none() {
            self.installed_bytes = other.installed_bytes;
        }
        if self.record_schema.is_none() {
            self.record_schema = other.record_schema.clone();
        }
        if self.provider.is_empty() {
            self.provider = other.provider.clone();
        }
    }

    fn attach_managed_app(&mut self, app: &Value) {
        let name = app.get("name").and_then(Value::as_str).unwrap_or_default();
        add_unique_string(&mut self.managed_apps, name);
        if let Some(instances) = app.get("instances").and_then(Value::as_array) {
            for instance in instances.iter().filter_map(Value::as_str) {
                add_unique_string(&mut self.managed_instances, instance);
            }
        }
        self.add_source("managed-sunshine");
        self.add_provider("managed-sunshine");
        if app
            .get("command_present")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            self.installed = true;
        }
    }

    fn to_json(&self) -> Value {
        let artwork = self.artwork.clone();
        let fallback = artwork
            .get("fallback")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let provider = if self.provider.is_empty() {
            "unknown".to_owned()
        } else {
            self.provider.clone()
        };
        let provider_name = provider_display(&provider);
        let card_status = if self.ready {
            "READY"
        } else if self.installed {
            "INSTALLED"
        } else if self.owned {
            "OWNED"
        } else {
            "AVAILABLE"
        };
        let card_tone = if self.ready {
            "good"
        } else if self.owned {
            "owned"
        } else if self.installed {
            "neutral"
        } else {
            "warn"
        };
        let status_label = if self.ready {
            if provider == "itch" {
                "Ready to play · itch".to_owned()
            } else {
                "Ready to play".to_owned()
            }
        } else if self.owned && self.installed {
            if provider == "steam" {
                "Installed on host · owned".to_owned()
            } else {
                format!("Installed on host · owned · {provider_name}")
            }
        } else if self.owned {
            "Owned in library".to_owned()
        } else if self.installed {
            format!("Installed · {provider_name}")
        } else {
            "Catalog title".to_owned()
        };
        json!({
            "id": self.id,
            "title": self.title,
            "kind": self.kind,
            "store": self.store,
            "platform": self.platform,
            "license": self.license,
            "app": self.app,
            "authorization": self.authorization,
            "controller": self.controller,
            "content_kind": self.content_kind,
            "launch_adapter": self.launch_adapter,
            "appid": self.appid,
            "has_manifest": self.has_manifest,
            "installed_bytes": self.installed_bytes,
            "record_schema": self.record_schema,
            "owned": self.owned,
            "installed": self.installed,
            "ready": self.ready,
            "card_status": card_status,
            "card_tone": card_tone,
            "status_label": status_label,
            "provider": provider,
            "providers": self.providers,
            "sources": self.sources,
            "aliases": self.aliases,
            "record_ids": self.record_ids,
            "managed_apps": self.managed_apps,
            "managed_instances": self.managed_instances,
            "detail_url": format!("/title/{}", self.id),
            "artwork": artwork,
            "artwork_url": artwork.pointer("/portrait/url").cloned().unwrap_or(Value::Null),
            "artwork_source": artwork.get("source").cloned().unwrap_or(Value::Null),
            "artwork_fallback": fallback,
            "artwork_fallback_reason": artwork.get("fallback_reason").cloned().unwrap_or(Value::Null),
            "launch_readiness": self.launch_readiness,
            "gpu_lease": self.gpu_lease,
        })
    }
}

fn find_title_index(
    titles: &[TitleDraft],
    ids: &[String],
    store: Option<&str>,
    title: Option<&str>,
) -> Option<usize> {
    for id in ids {
        if let Some(index) = titles.iter().position(|draft| {
            draft.id == *id
                || draft.aliases.iter().any(|alias| alias == id)
                || draft.record_ids.iter().any(|record| record == id)
        }) {
            return Some(index);
        }
    }
    if let (Some(store), Some(title)) = (store, title) {
        let wanted = crate::arcade_art::normalize_title(title);
        if !wanted.is_empty()
            && let Some(index) = titles.iter().position(|draft| {
                !draft.store.is_empty()
                    && draft.store == store
                    && crate::arcade_art::normalize_title(&draft.title) == wanted
            })
        {
            return Some(index);
        }
    }
    None
}

fn find_title_by_normalized_title(titles: &[TitleDraft], title: &str) -> Option<usize> {
    let wanted = crate::arcade_art::normalize_title(title);
    if wanted.is_empty() {
        return None;
    }
    titles
        .iter()
        .position(|draft| crate::arcade_art::normalize_title(&draft.title) == wanted)
}

/// Build the read-only library projection. Host paths, save roots, launch argv
/// and managed app commands never enter the returned document.
pub fn build(roots: &[PathBuf], sources: &Sources, vfs_prefix: &str) -> Value {
    let catalog_found = find_catalog(roots);
    let catalog_document = catalog_found.as_ref().map(|(_, document, _)| document);
    let (sessions, running_sessions, session_errors) =
        read_sessions(sources.session_root.as_deref());
    let (mut games, ready_games) = build_games(catalog_document, &sessions);
    let (mut records_items, records_available, records_error) =
        read_library_records(sources.records.as_ref());
    let managed_apps = read_managed_apps(sources.session_root.as_deref());

    let mut session_game_ids: HashMap<String, Vec<String>> = HashMap::new();
    for session in &sessions {
        for app in session
            .get("apps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(name) = app.get("name").and_then(Value::as_str) else {
                continue;
            };
            let ids: Vec<String> = app
                .get("game_ids")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            if !ids.is_empty() {
                let entry = session_game_ids.entry(name.to_owned()).or_default();
                for id in ids {
                    add_unique_string(entry, &id);
                }
            }
        }
    }

    let mut drafts: Vec<TitleDraft> = Vec::new();
    let mut dedup_merges: Vec<Value> = Vec::new();
    let mut catalog_ids: Vec<String> = Vec::new();
    for game in &games {
        let draft = TitleDraft::from_catalog_game(game, &sessions);
        catalog_ids.push(draft.id.clone());
        if let Some(index) = find_title_index(&drafts, std::slice::from_ref(&draft.id), None, None)
        {
            let other = draft.clone();
            drafts[index].merge_from(&other, &mut dedup_merges, "duplicate catalog title");
        } else {
            drafts.push(draft);
        }
    }

    let mut record_ids: Vec<String> = Vec::new();
    let mut record_schemas: BTreeMap<String, usize> = BTreeMap::new();
    for item in &records_items {
        let schema = item
            .get("schema")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        *record_schemas.entry(schema).or_insert(0) += 1;
        let draft = TitleDraft::from_record(item);
        record_ids.push(draft.id.clone());
        let ids = vec![draft.id.clone()];
        if let Some(index) = find_title_index(
            &drafts,
            &ids,
            Some(draft.store.as_str()),
            Some(draft.title.as_str()),
        ) {
            let canonical = drafts[index].id.clone();
            let alias = draft.id.clone();
            let mut other = draft.clone();
            other.id = alias;
            drafts[index].merge_from(
                &other,
                &mut dedup_merges,
                &format!("canonical record {canonical} merged across aliases"),
            );
        } else {
            drafts.push(draft);
        }
    }

    let mut managed_titles_audit: Vec<Value> = Vec::new();
    let mut managed_excluded_audit: Vec<Value> = Vec::new();
    for app in &managed_apps {
        let name = app.get("name").and_then(Value::as_str).unwrap_or_default();
        if let Some(reason) = managed_non_title_reason(name) {
            managed_excluded_audit.push(json!({
                "name": name,
                "reason": reason,
                "instances": app.get("instances").cloned().unwrap_or(Value::Null),
            }));
            continue;
        }
        let session_ids = session_game_ids.get(name).cloned().unwrap_or_default();
        let mut index = if session_ids.is_empty() {
            None
        } else {
            find_title_index(&drafts, &session_ids, None, None)
        };
        let base = strip_parentheticals(name);
        if index.is_none() {
            index = find_title_by_normalized_title(&drafts, &base);
        }
        if let Some(idx) = index {
            let canonical = drafts[idx].id.clone();
            drafts[idx].attach_managed_app(app);
            managed_titles_audit.push(json!({
                "app": name,
                "canonical": canonical,
                "disposition": "merged-existing",
            }));
        } else {
            let mut draft = TitleDraft::from_managed_app(app);
            let base_id = draft.id.clone();
            let mut suffix = 2usize;
            while drafts.iter().any(|existing| existing.id == draft.id) {
                draft.id = format!("{base_id}-{suffix}");
                suffix += 1;
            }
            let canonical = draft.id.clone();
            drafts.push(draft);
            managed_titles_audit.push(json!({
                "app": name,
                "canonical": canonical,
                "disposition": "added-managed-title",
            }));
        }
    }

    // Attach responsive artwork projection from CID manifests. Known official
    // sources stay pending only until hydrated; titles with no verified source
    // receive an explicit provider/reason fallback rather than disappearing.
    let title_ids: Vec<String> = drafts.iter().map(|draft| draft.id.clone()).collect();
    let manifests = crate::arcade_art::load_manifests(vfs_prefix, &title_ids);
    for draft in &mut drafts {
        draft.artwork = artwork_for(&draft.id, &draft.title, &draft.provider, &manifests);
    }
    for game in &mut games {
        let id = game
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = game
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_owned();
        let provider = provider_for_catalog_game(game);
        let art = artwork_for(&id, &title, &provider, &manifests);
        game["provider"] = json!(provider);
        game["artwork_url"] = art["portrait"]["url"].clone();
        game["artwork_source"] = art["source"].clone();
        game["artwork_fallback"] = art["fallback"].clone();
        game["artwork"] = art;
    }
    for item in &mut records_items {
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_owned();
        let provider = item
            .get("store")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let art = artwork_for(&id, &title, &provider, &manifests);
        item["provider"] = json!(provider);
        item["artwork_url"] = art["portrait"]["url"].clone();
        item["artwork_source"] = art["source"].clone();
        item["artwork_fallback"] = art["fallback"].clone();
        item["artwork"] = art;
    }

    let titles: Vec<Value> = drafts.iter().map(TitleDraft::to_json).collect();
    let mut represented: HashSet<String> = HashSet::new();
    for draft in &drafts {
        represented.insert(draft.id.clone());
        for alias in &draft.aliases {
            represented.insert(alias.clone());
        }
        for record_id in &draft.record_ids {
            represented.insert(record_id.clone());
        }
        for app in &draft.managed_apps {
            represented.insert(app.clone());
        }
    }
    let mut target_ids: Vec<String> = Vec::new();
    for id in catalog_ids.iter().chain(record_ids.iter()) {
        add_unique_string(&mut target_ids, id);
    }
    for app in &managed_titles_audit {
        if let Some(name) = app.get("app").and_then(Value::as_str) {
            add_unique_string(&mut target_ids, name);
        }
    }
    let missing_targets: Vec<String> = target_ids
        .iter()
        .filter(|target| !represented.contains(*target))
        .cloned()
        .collect();
    let represented_ids: Vec<String> = {
        let mut values: Vec<String> = represented.into_iter().collect();
        values.sort();
        values
    };

    let artwork_vfs = titles
        .iter()
        .filter(|title| title.pointer("/artwork/source").and_then(Value::as_str) == Some("vfs-cid"))
        .count();
    let artwork_fallback = titles
        .iter()
        .filter(|title| title.pointer("/artwork/fallback").and_then(Value::as_bool) == Some(true))
        .count();
    let artwork_pending = titles
        .iter()
        .filter(|title| {
            title.pointer("/artwork/source").and_then(Value::as_str) == Some("pending-hydration")
        })
        .count();
    let artwork_generated = artwork_fallback + artwork_pending;
    let artwork_fallbacks: Vec<Value> = titles
        .iter()
        .filter(|title| title.pointer("/artwork/fallback").and_then(Value::as_bool) == Some(true))
        .map(|title| {
            json!({
                "id": title.get("id").cloned().unwrap_or(Value::Null),
                "title": title.get("title").cloned().unwrap_or(Value::Null),
                "provider": title.get("provider").cloned().unwrap_or(Value::Null),
                "reason": title.pointer("/artwork/fallback_reason").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let artwork_screenshots = manifests
        .values()
        .filter_map(|manifest| {
            manifest
                .pointer("/assets/screenshots")
                .and_then(Value::as_array)
        })
        .map(Vec::len)
        .sum::<usize>();
    let artwork_role_count = |role: &str| {
        manifests
            .values()
            .filter(|manifest| {
                manifest
                    .pointer(&format!("/assets/{role}/variants"))
                    .and_then(Value::as_object)
                    .is_some_and(|variants| !variants.is_empty())
            })
            .count()
    };
    let artwork_portraits = artwork_role_count("portrait");
    let artwork_heroes = artwork_role_count("hero");
    let artwork_capsules = artwork_role_count("capsule");
    let (catalog_available, catalog_digest, catalog_source) = match &catalog_found {
        Some((_, document, digest)) => (
            true,
            Some(digest.clone()),
            document
                .get("source")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
        ),
        None => (false, None, None),
    };
    let book = sources
        .records
        .as_ref()
        .map(|binding| binding.book.clone())
        .unwrap_or_else(|| "fpl/avery/library".into());
    let owned_titles = titles
        .iter()
        .filter(|title| title.get("owned").and_then(Value::as_bool) == Some(true))
        .count();
    let installed_titles = titles
        .iter()
        .filter(|title| title.get("installed").and_then(Value::as_bool) == Some(true))
        .count();
    let ready_titles = titles
        .iter()
        .filter(|title| title.get("ready").and_then(Value::as_bool) == Some(true))
        .count();
    let titles_count = titles.len();
    json!({
        "schema": "fungos.arcade.library.v1",
        "generated_at_ms": now_ms(),
        "catalog": {
            "schema": CATALOG_SCHEMA,
            "available": catalog_available,
            "metadata_only": true,
            "source": catalog_source,
            "digest": catalog_digest,
        },
        "records": {
            "book": book,
            "schema": STEAM_APP_SCHEMA,
            "available": records_available,
            "count": records_items.len(),
            "error": records_error,
            "items": records_items,
        },
        "sessions": {
            "schema": SESSION_SCHEMA,
            "count": sessions.len(),
            "running": running_sessions,
            "errors": session_errors,
            "instances": sessions,
        },
        "games": games,
        "titles": titles,
        "summary": {
            "games": games.len(),
            "ready_games": ready_games,
            "library_records": records_items.len(),
            "titles": titles_count,
            "catalog_titles": catalog_ids.len(),
            "managed_apps": managed_apps.len(),
            "managed_title_apps": managed_titles_audit.len(),
            "managed_non_title_apps": managed_excluded_audit.len(),
            "ready_titles": ready_titles,
            "owned_titles": owned_titles,
            "installed_titles": installed_titles,
            "sessions_running": running_sessions,
            "artwork_vfs": artwork_vfs,
            "artwork_generated": artwork_generated,
            "artwork_fallback": artwork_fallback,
            "artwork_pending": artwork_pending,
            "artwork_total_titles": titles_count,
            "artwork_coverage": artwork_vfs.checked_mul(100).and_then(|value| value.checked_div(titles_count)).unwrap_or(0),
            "artwork_portraits": artwork_portraits,
            "artwork_heroes": artwork_heroes,
            "artwork_capsules": artwork_capsules,
            "artwork_screenshots": artwork_screenshots,
        },
        "audit": {
            "schema": "fungos.arcade.library.audit.v1",
            "catalog_games": {
                "count": catalog_ids.len(),
                "ids": catalog_ids,
            },
            "canonical_records": {
                "count": records_items.len(),
                "ids": record_ids,
                "schemas": record_schemas,
            },
            "managed_apps": {
                "count": managed_apps.len(),
                "title_apps": managed_titles_audit,
                "non_title_apps": managed_excluded_audit,
            },
            "titles_count": titles_count,
            "missing_targets": missing_targets,
            "represented_ids": represented_ids,
            "deduplicated": dedup_merges,
            "artwork_fallbacks": artwork_fallbacks,
        },
        "store_connections": store_connections(),
        "privacy": {
            "host_paths_exposed": false,
            "save_roots_exposed": false,
            "launch_argv_exposed": false,
            "credentials_exposed": false,
        },
        "ui": {
            "surface": "arcade.myc",
            "spore": "dev.fungos.arcade.library",
            "template": "web/arcade_library.soil",
            "mode": "read-only",
        },
    })
}

/// Account connection UX without login or secret access. This checks only
/// whether known local metadata files exist; it never opens credential files,
/// never performs a login, and never returns a path.
fn store_connections() -> Value {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let itch_db_present = home
        .as_ref()
        .is_some_and(|home| home.join(".config/itch/db/butler.db").exists());
    let itch_creds_present = home
        .as_ref()
        .is_some_and(|home| home.join(".config/itch/butler_creds").exists());
    let itch_state = if itch_creds_present {
        "connected-local"
    } else if itch_db_present {
        "local-library-no-account"
    } else {
        "not-connected"
    };
    let itch_detail = if itch_creds_present {
        "A local itch sign-in marker exists on this host. The viewer never opens credential files or reads tokens."
    } else if itch_db_present {
        "A local itch library database exists, but no account connection marker is present; installed titles can still be imported read-only."
    } else {
        "No itch.io account connection is present on this host."
    };
    json!({
        "steam": {
            "label": "Steam",
            "state": "records-connected",
            "detail": "Titles come from the canonical fpl/avery/library Records book; Steam itself owns client login and launches.",
            "action": "Existing read-only Steam metadata import",
            "login_performed": false,
            "secrets_read": false
        },
        "itch": {
            "label": "itch.io",
            "state": itch_state,
            "detail": itch_detail,
            "action": "Sign in yourself in the desktop itch app on the host, or run the bundled butler login command in your own terminal and finish the browser prompt. This viewer never asks for passwords, tokens, or credential files.",
            "local_library_present": itch_db_present,
            "credential_marker_present": itch_creds_present,
            "login_performed": false,
            "secrets_read": false
        },
        "gog": {
            "label": "GOG",
            "state": "offline-no-account",
            "detail": "Installed offline GOG titles need no account in the viewer.",
            "action": "Use the existing read-only installed-manifest inventory; no credentials are requested.",
            "login_performed": false,
            "secrets_read": false
        },
        "epic": {
            "label": "Epic / Heroic",
            "state": "authorization-required",
            "detail": "Epic titles require sign-in in the host Epic or Heroic client before launch.",
            "action": "Sign in yourself in Heroic or the Epic client on the host. The viewer never handles Epic credentials.",
            "login_performed": false,
            "secrets_read": false
        },
        "standalone": {
            "label": "Standalone",
            "state": "ready",
            "detail": "Open-license and standalone titles need no store account.",
            "action": "Ready from the canonical catalog",
            "login_performed": false,
            "secrets_read": false
        }
    })
}

#[cfg(feature = "vfs")]
fn read_vfs_relative(vfs_prefix: &str, relative: &str) -> Option<(String, Vec<u8>)> {
    let workspace = crate::web::workspace_root();
    let mut vfs = fungos_vfs::Vfs::open_with_role(&workspace, fungos_vfs::NodeRole::Full).ok()?;
    let path = format!("{vfs_prefix}/{relative}")
        .trim_start_matches('/')
        .to_owned();
    let bytes = vfs.get(&path).ok()?;
    let media_type = vfs
        .file(&path)
        .ok()
        .flatten()
        .map(|entry| entry.media_type)
        .unwrap_or_else(|| {
            if relative.ends_with(".svg") {
                "image/svg+xml".into()
            } else if relative.ends_with(".jpg") || relative.ends_with(".jpeg") {
                "image/jpeg".into()
            } else if relative.ends_with(".png") {
                "image/png".into()
            } else if relative.ends_with(".webp") {
                "image/webp".into()
            } else {
                "application/octet-stream".into()
            }
        });
    Some((media_type, bytes))
}

#[cfg(not(feature = "vfs"))]
fn read_vfs_relative(_vfs_prefix: &str, _relative: &str) -> Option<(String, Vec<u8>)> {
    None
}

#[cfg(feature = "vfs")]
fn cache_vfs_relative(vfs_prefix: &str, relative: &str, bytes: &[u8], media_type: &str) -> bool {
    let workspace = crate::web::workspace_root();
    let Ok(mut vfs) = fungos_vfs::Vfs::open_with_role(&workspace, fungos_vfs::NodeRole::Full)
    else {
        return false;
    };
    let path = format!("{vfs_prefix}/{relative}")
        .trim_start_matches('/')
        .to_owned();
    vfs.put(&path, bytes, media_type, fungos_vfs::Expect::Any)
        .is_ok()
}

#[cfg(not(feature = "vfs"))]
fn cache_vfs_relative(
    _vfs_prefix: &str,
    _relative: &str,
    _bytes: &[u8],
    _media_type: &str,
) -> bool {
    false
}

fn steam_appid_from_id(id: &str) -> Option<&str> {
    let appid = id.strip_prefix("steam-")?;
    (!appid.is_empty() && appid.len() <= 10 && appid.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(appid)
}

/// Fetch the official public Steam header capsule for one appid. No account,
/// credential, token or user-specific URL is involved; redirects are disabled
/// and only the exact Valve CDN path is accepted.
fn fetch_steam_header(appid: &str) -> Option<(String, Vec<u8>)> {
    if !appid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let url = format!("https://cdn.cloudflare.steamstatic.com/steam/apps/{appid}/header.jpg");
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(8))
        .redirects(0)
        .build();
    let response = agent
        .get(&url)
        .set("User-Agent", "loam-arcade-artwork/0.1")
        .call()
        .ok()?;
    if response.status() != 200 {
        return None;
    }
    let media_type = response
        .header("content-type")
        .unwrap_or_default()
        .to_owned();
    if !media_type.starts_with("image/jpeg") && !media_type.starts_with("image/png") {
        return None;
    }
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(2_000_001)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.is_empty() || bytes.len() > 2_000_000 {
        return None;
    }
    let mime = if media_type.starts_with("image/png") {
        "image/png"
    } else {
        "image/jpeg"
    };
    Some((mime.to_owned(), bytes))
}

#[cfg(feature = "vfs")]
fn lookup_vfs_artwork(vfs_prefix: &str, id: &str) -> Option<(String, String)> {
    let workspace = crate::web::workspace_root();
    let vfs = fungos_vfs::Vfs::open_with_role(&workspace, fungos_vfs::NodeRole::Full).ok()?;
    for extension in ["svg", "png", "jpg", "jpeg", "webp"] {
        let relative = format!("artwork/{id}.{extension}");
        let path = format!("{vfs_prefix}/{relative}")
            .trim_start_matches('/')
            .to_owned();
        if vfs.file(&path).ok().flatten().is_some() {
            return Some(("vfs".into(), relative));
        }
    }
    None
}

#[cfg(not(feature = "vfs"))]
fn lookup_vfs_artwork(_vfs_prefix: &str, _id: &str) -> Option<(String, String)> {
    None
}

pub fn artwork(
    id: &str,
    title: Option<&str>,
    requested_path: Option<&str>,
    vfs_prefix: &str,
) -> Result<(String, Vec<u8>), String> {
    if !safe_id(id) {
        return Err("invalid artwork id".into());
    }
    if let Some(relative) = requested_path {
        let relative = relative.trim_start_matches('/');
        if relative.split('/').any(|part| part == ".." || part == ".") {
            return Err("invalid artwork path".into());
        }
        if let Some(found) = read_vfs_relative(vfs_prefix, relative) {
            return Ok(found);
        }
    }
    // Authorized public artwork hydration: only Steam appids, only the exact
    // Valve CDN header path, with the result cached in the canonical VFS CAS.
    if requested_path.is_none()
        && let Some(appid) = steam_appid_from_id(id)
    {
        if let Some((_, relative)) = lookup_vfs_artwork(vfs_prefix, id)
            && let Some(found) = read_vfs_relative(vfs_prefix, &relative)
        {
            return Ok(found);
        }
        if let Some((mime, bytes)) = fetch_steam_header(appid) {
            let extension = if mime == "image/png" { "png" } else { "jpg" };
            let relative = format!("artwork/{id}.{extension}");
            let _ = cache_vfs_relative(vfs_prefix, &relative, &bytes, &mime);
            return Ok((mime, bytes));
        }
    }
    let monogram = monogram(title.unwrap_or(id));
    let title = title.unwrap_or(id);
    let digest = Sha256::digest(id.as_bytes());
    let hue = (u32::from(digest[0]) * 360 / 255) as u16;
    let hue2 = ((u32::from(digest[1]) * 360 / 255 + 40) % 360) as u16;
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360" role="img" aria-label="{title}">
<defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="hsl({hue} 46% 26%)"/><stop offset="1" stop-color="hsl({hue2} 58% 12%)"/></linearGradient></defs>
<rect width="640" height="360" fill="url(#g)"/>
<circle cx="530" cy="72" r="120" fill="hsl({hue} 70% 62%)" fill-opacity=".12"/>
<circle cx="108" cy="310" r="150" fill="hsl({hue2} 72% 64%)" fill-opacity=".10"/>
<text x="42" y="242" font-family="system-ui,-apple-system,Segoe UI,sans-serif" font-size="132" font-weight="800" fill="#f5f1e6" fill-opacity=".92">{monogram}</text>
<text x="44" y="322" font-family="system-ui,-apple-system,Segoe UI,sans-serif" font-size="22" font-weight="600" fill="#f5f1e6" fill-opacity=".72">{title}</text>
</svg>"##,
        title = xml_escape(title),
        monogram = xml_escape(&monogram),
    );
    Ok(("image/svg+xml".into(), svg.into_bytes()))
}

fn monogram(value: &str) -> String {
    let mut letters = String::new();
    for word in value
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
    {
        if let Some(ch) = word.chars().next() {
            letters.push(ch.to_ascii_uppercase());
        }
        if letters.len() == 2 {
            break;
        }
    }
    if letters.is_empty() {
        "AR".into()
    } else if letters.len() == 1 {
        format!("{letters}·")
    } else {
        letters
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Validate and normalize a generated artwork request path from the query.
pub fn parse_artwork_query(query: &str) -> (Option<String>, Option<String>) {
    let title = crate::web::query_value_pub(query, "title");
    let path = crate::web::query_value_pub(query, "path");
    (title, path)
}

pub fn safe_query_id_from_path(path: &str) -> Option<&str> {
    let raw = path.strip_prefix("/api/arcade/artwork/")?;
    let raw = raw.split('?').next().unwrap_or(raw);
    let id = raw.split('.').next().unwrap_or(raw);
    safe_id(id).then_some(id)
}

const LIBRARY_FILTERS: [(&str, &str); 4] = [
    ("all", "All"),
    ("installed", "Installed"),
    ("ready", "Ready to Play"),
    ("owned-uninstalled", "Owned / not installed"),
];

fn normalize_filter(raw: &str) -> &'static str {
    LIBRARY_FILTERS
        .iter()
        .find(|(key, _)| *key == raw.trim().to_ascii_lowercase())
        .map(|(key, _)| *key)
        .unwrap_or("all")
}

fn filter_label(filter: &str) -> &'static str {
    LIBRARY_FILTERS
        .iter()
        .find(|(key, _)| *key == filter)
        .map(|(_, label)| *label)
        .unwrap_or("All")
}

fn title_bool(title: &Value, key: &str) -> bool {
    title.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn title_matches_filter(title: &Value, filter: &str) -> bool {
    match filter {
        "installed" => title_bool(title, "installed"),
        "ready" => {
            title_bool(title, "ready")
                || title
                    .pointer("/launch_readiness/ready")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        }
        "owned-uninstalled" => title_bool(title, "owned") && !title_bool(title, "installed"),
        _ => true,
    }
}

fn title_matches_query(title: &Value, query: &str) -> bool {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return true;
    }
    let mut haystack = title
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    for alias in title
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        haystack.push('\n');
        haystack.push_str(&alias.to_lowercase());
    }
    terms.iter().all(|term| haystack.contains(term))
}

fn percent_encode_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn filter_query_string(filter: &str, query: &str) -> String {
    let filter = normalize_filter(filter);
    let query = query.trim();
    let mut parts = Vec::new();
    if filter != "all" {
        parts.push(format!("filter={}", percent_encode_component(filter)));
    }
    if !query.is_empty() {
        parts.push(format!("q={}", percent_encode_component(query)));
    }
    parts.join("&")
}

fn filter_href(filter: &str, query: &str) -> String {
    let params = filter_query_string(filter, query);
    if params.is_empty() {
        "/".to_owned()
    } else {
        format!("/?{params}")
    }
}

pub(crate) fn return_to_library_url(query: &str, filter: &str) -> String {
    filter_href(filter, query)
}

pub(crate) fn attach_library_view(library: &mut Value, query: &str, filter: &str) {
    let filter = normalize_filter(filter);
    let query = query.trim();
    let titles = library
        .get("titles")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_count = titles.len();
    let mut counts = BTreeMap::new();
    for (key, _) in LIBRARY_FILTERS {
        counts.insert(
            key,
            titles
                .iter()
                .filter(|title| title_matches_filter(title, key))
                .count(),
        );
    }
    let mut visible = Vec::new();
    for title in &titles {
        if title_matches_filter(title, filter) && title_matches_query(title, query) {
            let mut item = title.clone();
            let id = title.get("id").and_then(Value::as_str).unwrap_or_default();
            let params = filter_query_string(filter, query);
            item["library_href"] = json!(if params.is_empty() {
                format!("/title/{id}")
            } else {
                format!("/title/{id}?{params}")
            });
            visible.push(item);
        }
    }
    let visible_count = visible.len();
    let filters: Vec<Value> = LIBRARY_FILTERS
        .iter()
        .map(|(key, label)| {
            json!({
                "key": key,
                "label": label,
                "count": counts.get(key).copied().unwrap_or(0),
                "active": *key == filter,
                "href": filter_href(key, query),
            })
        })
        .collect();
    let active_label = filter_label(filter);
    let empty_title = if total_count == 0 {
        "No titles yet"
    } else {
        "No titles match"
    };
    let empty_message = if total_count == 0 {
        "The merged Arcade catalog and canonical library records are empty.".to_owned()
    } else if !query.is_empty() && filter != "all" {
        format!(
            "No {active_label} titles match \"{query}\". Try another title or alias, or show all titles."
        )
    } else if !query.is_empty() {
        format!("No titles match \"{query}\". Try another title or alias, or show all titles.")
    } else {
        format!(
            "No titles in {active_label} right now. Show all titles to browse the full library."
        )
    };
    let result_summary = if query.is_empty() && filter == "all" && visible_count == total_count {
        format!("{total_count} titles")
    } else if visible_count == 1 {
        format!("Showing 1 of {total_count} titles")
    } else {
        format!("Showing {visible_count} of {total_count} titles")
    };
    let search_clear_href = filter_href(filter, "");
    let all_href = "/".to_owned();
    library["view"] = json!({
        "schema": "fungos.arcade.library_view.v1",
        "filter": filter,
        "filter_label": active_label,
        "query": query,
        "query_present": !query.is_empty(),
        "total_count": total_count,
        "visible_count": visible_count,
        "counts": counts,
        "filters": filters,
        "titles": visible,
        "result_summary": result_summary,
        "section_title": if filter == "all" { "All titles".to_owned() } else { format!("{active_label} · {visible_count}") },
        "clear_search_href": search_clear_href,
        "all_href": all_href,
        "empty_title": empty_title,
        "empty_message": empty_message,
        "no_matches": visible_count == 0,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package_with_catalog(root: &Path) {
        let package = root.join("sunshine-managed");
        fs::create_dir_all(package.join("resources")).unwrap();
        fs::write(
            package.join("spore.toml"),
            r#"schema = 1
[spore]
id = "dev.fungos.sunshine.managed"
name = "sunshine-managed"
version = "0.1.0"
license = "MIT"
summary = "fixture"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[launch]
default = "canvas"
surfaces = ["canvas"]
[ui]
entry = "ui/status.lua"
"#,
        )
        .unwrap();
        fs::write(
            package.join("resources/canvas-games.json"),
            serde_json::to_vec(&json!({
                "schema": "canvas.arcade.games.v2",
                "source": "agora-one host Spore dev.fungos.sunshine.managed",
                "metadata_only": true,
                "games": [{
                    "id": "space-game",
                    "title": "Space Game",
                    "platform": "Wii U",
                    "license": "MIT",
                    "store": "standalone",
                    "authorization": "open-license",
                    "app": "Cemu Space Game (open-source homebrew)",
                    "controller": "gamepad",
                    "content": {
                        "kind": "cemu_elf",
                        "reference": "/home/secret/space.elf",
                        "save_root": "/home/secret/mlc01",
                        "launch_adapter": "cemu"
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn session_fixture(root: &Path) {
        let instance = root.join("arcade");
        fs::create_dir_all(&instance).unwrap();
        fs::write(
            instance.join("session.json"),
            serde_json::to_vec(&json!({
                "schema": "fungos.sunshine.session.v1",
                "state": "running",
                "host": {"name": "agora-one"},
                "capabilities": ["moonlight", "gpu.lease", "launch.native_linux"],
                "gpu_lease": {"kind": "nvenc-session", "exclusive": true, "ttl_ms": 120000},
                "video": {"requested_codec": "hevc", "actual_codec": "hevc_nvenc", "resolution": "1920x1080", "fps": 60, "encoder": "nvenc"},
                "apps": [{
                    "name": "Cemu Space Game (open-source homebrew)",
                    "game_ids": ["space-game"],
                    "controller": "gamepad",
                    "launch_adapter": "cemu",
                    "command": ["/home/secret/launcher", "--game", "/home/secret/space.elf"]
                }],
                "observability": {"sunshine_log": "/home/secret/sunshine.log"},
                "updated_at": "2026-12-17T00:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[cfg(feature = "records")]
    fn records_fixture(root: &Path) -> RecordsBinding {
        fs::create_dir_all(root).unwrap();
        let device = root.join("device_id");
        let mut store = fungos_records::Store::open(root, &device).unwrap();
        store
            .put_record(
                "fpl/avery/library",
                "steam_app/[\"233150\"]",
                STEAM_APP_SCHEMA,
                1,
                json!({
                    "appid": 233150,
                    "name": "LUFTRAUSERS",
                    "provider_platform": "windows",
                    "installed_bytes": 104857600,
                    "local_path": "/home/secret/SteamLibrary",
                    "manifest": {
                        "bytes": 742,
                        "cache_label": "steam-library/233150/appmanifest_233150.acf"
                    }
                }),
            )
            .unwrap();
        RecordsBinding {
            root: root.to_path_buf(),
            book: "fpl/avery/library".into(),
            collection: "library".into(),
        }
    }

    #[test]
    fn projection_joins_catalog_records_and_sessions_without_host_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("spores");
        fs::create_dir_all(&root).unwrap();
        package_with_catalog(&root);
        let sessions = temp.path().join("sessions");
        session_fixture(&sessions);
        #[cfg(feature = "records")]
        let records = Some(records_fixture(&temp.path().join("records")));
        #[cfg(not(feature = "records"))]
        let records = None;
        let library = build(
            &[root],
            &Sources {
                records,
                session_root: Some(sessions),
            },
            "",
        );
        assert_eq!(library["schema"], "fungos.arcade.library.v1");
        assert_eq!(library["catalog"]["available"], true);
        assert_eq!(library["catalog"]["schema"], CATALOG_SCHEMA);
        assert_eq!(library["games"].as_array().unwrap().len(), 1);
        assert_eq!(library["games"][0]["id"], "space-game");
        assert_eq!(library["games"][0]["launch_readiness"]["state"], "ready");
        assert_eq!(library["games"][0]["launch_readiness"]["ready"], true);
        assert_eq!(library["sessions"]["running"], 1);
        assert_eq!(library["sessions"]["instances"][0]["instance"], "arcade");
        #[cfg(feature = "records")]
        {
            assert_eq!(library["records"]["available"], true);
            assert_eq!(library["records"]["count"], 1);
            assert_eq!(library["records"]["items"][0]["title"], "LUFTRAUSERS");
            assert_eq!(library["records"]["items"][0]["store"], "steam");
            assert_eq!(library["records"]["items"][0]["has_manifest"], true);
        }
        let text = serde_json::to_string(&library).unwrap();
        assert!(!text.contains("/home/secret"));
        for forbidden in [
            "\"save_root\":",
            "\"reference\":",
            "\"cache_label\":",
            "\"local_path\":",
            "\"sunshine_log\":",
            "\"command\":",
        ] {
            assert!(
                !text.contains(forbidden),
                "leaked key {forbidden} in {text}"
            );
        }
        assert_eq!(library["privacy"]["host_paths_exposed"], false);
    }

    #[test]
    fn missing_sources_are_explicit_and_still_safe() {
        let library = build(
            &[],
            &Sources {
                records: None,
                session_root: None,
            },
            "",
        );
        assert_eq!(library["catalog"]["available"], false);
        assert_eq!(library["records"]["available"], false);
        assert_eq!(library["games"].as_array().unwrap().len(), 0);
        assert_eq!(library["sessions"]["running"], 0);
        assert_eq!(library["privacy"]["host_paths_exposed"], false);
    }

    #[test]
    fn union_dedups_records_managed_apps_and_explicit_fallbacks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("spores");
        let package = root.join("sunshine-managed");
        fs::create_dir_all(package.join("resources")).unwrap();
        fs::write(
            package.join("spore.toml"),
            r#"schema = 1
[spore]
id = "dev.fungos.sunshine.managed"
name = "sunshine-managed"
version = "0.1.0"
license = "MIT"
summary = "fixture"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[launch]
default = "canvas"
surfaces = ["canvas"]
[ui]
entry = "ui/status.lua"
"#,
        )
        .unwrap();
        fs::write(
            package.join("resources/canvas-games.json"),
            serde_json::to_vec(&json!({
                "schema": "canvas.arcade.games.v2",
                "metadata_only": true,
                "games": [
                    {
                        "id": "space-game", "title": "Space Game", "platform": "Wii U",
                        "license": "MIT", "store": "standalone", "authorization": "open-license",
                        "app": "Cemu Space Game", "controller": "gamepad",
                        "content": {"kind": "cemu_elf", "launch_adapter": "cemu", "reference": "/home/secret/space.elf"}
                    },
                    {
                        "id": "house-party", "title": "House Party", "platform": "Windows",
                        "license": "NOASSERTION", "store": "itch",
                        "authorization": "founder-authorized-existing-windows-install",
                        "app": "House Party (itch.io / Wine)", "controller": "gamepad",
                        "content": {"kind": "wine", "launch_adapter": "wine", "reference": "/home/secret/HouseParty.exe"}
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let sessions = temp.path().join("sessions");
        for instance in ["arcade", "founder"] {
            let dir = sessions.join(instance);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("session.json"),
                serde_json::to_vec(&json!({
                    "schema": "fungos.sunshine.session.v1",
                    "state": "running",
                    "host": {"name": "agora-one"},
                    "capabilities": ["moonlight", "gpu.lease", "launch.native_linux", "launch.wine"],
                    "gpu_lease": {"kind": "nvenc-session", "exclusive": true, "ttl_ms": 120000},
                    "apps": [
                        {"name": "Cemu Space Game (open-source homebrew)", "game_ids": ["space-game"], "controller": "gamepad", "launch_adapter": "cemu", "command": ["/home/secret/cemu"]},
                        {"name": "House Party (itch.io / Wine)", "game_ids": ["house-party"], "controller": "gamepad", "launch_adapter": "wine", "command": ["/home/secret/wine"]}
                    ]
                }))
                .unwrap(),
            )
            .unwrap();
            let apps = vec![
                json!({"name": "Desktop"}),
                json!({"name": "Minecraft Prism Launcher (login)", "detached": ["/home/secret/prism"]}),
                json!({"name": "Minecraft Java 1.8.9", "detached": ["/home/secret/prism", "-l", "1.8.9"]}),
                json!({"name": "Minecraft Java 1.12.2", "detached": ["/home/secret/prism", "-l", "1.12.2"]}),
                json!({"name": "Minecraft Java 26.4", "detached": ["/home/secret/prism", "-l", "26.4"]}),
                json!({"name": "Cemu Space Game (open-source homebrew)", "detached": ["/home/secret/cemu"]}),
                json!({"name": "House Party (itch.io / Wine)", "detached": ["/home/secret/wine"]}),
                json!({"name": "Stellaris (Steam)", "detached": ["/home/secret/steam", "-applaunch", "281990"]}),
                json!({"name": "Steam Big Picture", "detached": ["/home/secret/steam", "-bigpicture"]}),
            ];
            fs::write(
                dir.join("apps.json"),
                serde_json::to_vec(&json!({"apps": apps})).unwrap(),
            )
            .unwrap();
        }
        let records_root = temp.path().join("records");
        fs::create_dir_all(&records_root).unwrap();
        let device = records_root.join("device_id");
        let mut store = fungos_records::Store::open(&records_root, &device).unwrap();
        store
            .put_record(
                "fpl/avery/library",
                "steam_app/[\"281990\"]",
                STEAM_APP_SCHEMA,
                1,
                json!({"appid": 281990, "name": "Stellaris", "provider_platform": "windows", "installed_bytes": 100, "local_path": "/home/secret/SteamLibrary", "manifest": {"bytes": 10, "cache_label": "steam/281990/acf"}}),
            )
            .unwrap();
        store
            .put_record(
                "fpl/avery/library",
                "steam_app/[\"233150\"]",
                STEAM_APP_SCHEMA,
                1,
                json!({"appid": 233150, "name": "LUFTRAUSERS", "provider_platform": "windows", "installed_bytes": 100, "manifest": {"bytes": 10}}),
            )
            .unwrap();
        store
            .put_record(
                "fpl/avery/library",
                "game_manifest/[\"itch-house-party\"]",
                GAME_MANIFEST_SCHEMA,
                1,
                json!({
                    "id": "itch-house-party", "title": "House Party", "platform": "Windows",
                    "license": "NOASSERTION", "store": "itch", "authorization": "installed-manifest",
                    "app": "House Party (itch)", "controller": "gamepad",
                    "content": {"kind": "wine", "launch_adapter": "wine", "reference": "/home/secret/HouseParty.exe"},
                    "provenance": {"manifest_path": "/home/secret/house-party.itch.toml"},
                    "manifest_cas": {"content_id": "blake3:abc"}
                }),
            )
            .unwrap();
        let binding = RecordsBinding {
            root: records_root,
            book: "fpl/avery/library".into(),
            collection: "library".into(),
        };
        let library = build(
            &[root],
            &Sources {
                records: Some(binding),
                session_root: Some(sessions),
            },
            "",
        );
        let titles = library["titles"].as_array().unwrap();
        assert_eq!(titles.len(), 7, "titles: {titles:?}");
        let house = titles
            .iter()
            .find(|title| title["id"] == "house-party")
            .unwrap();
        assert_eq!(house["store"], "itch");
        assert_eq!(house["provider"], "itch");
        assert_eq!(house["ready"], true);
        assert_eq!(house["owned"], true);
        assert!(
            house["aliases"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "itch-house-party")
        );
        assert!(
            house["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "canonical-records")
        );
        assert!(
            house["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "managed-sunshine")
        );
        assert_eq!(house["artwork"]["source"], "fallback");
        assert_eq!(house["artwork"]["fallback"], true);
        assert!(
            house["artwork"]["fallback_reason"]
                .as_str()
                .unwrap()
                .contains("itch")
        );
        let stellaris = titles
            .iter()
            .find(|title| title["id"] == "steam-281990")
            .unwrap();
        assert!(
            stellaris["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|value| value == "managed-sunshine")
        );
        assert_eq!(stellaris["provider"], "steam");
        for version in ["1.8.9", "1.12.2", "26.4"] {
            let id = format!("minecraft-java-{version}");
            let minecraft = titles.iter().find(|title| title["id"] == id).unwrap();
            assert_eq!(minecraft["provider"], "managed-sunshine");
            assert_eq!(minecraft["installed"], true);
            assert_eq!(minecraft["card_status"], "INSTALLED");
            assert_eq!(minecraft["artwork"]["source"], "fallback");
            assert_eq!(minecraft["artwork"]["fallback"], true);
        }
        assert_eq!(
            library["audit"]["missing_targets"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        let non_title = library["audit"]["managed_apps"]["non_title_apps"]
            .as_array()
            .unwrap();
        assert!(non_title.iter().any(|app| app["name"] == "Desktop"));
        assert!(
            non_title
                .iter()
                .any(|app| app["name"] == "Minecraft Prism Launcher (login)")
        );
        assert!(
            non_title
                .iter()
                .any(|app| app["name"] == "Steam Big Picture")
        );
        assert_eq!(library["summary"]["artwork_fallback"], 4);
        let text = serde_json::to_string(&library).unwrap();
        assert!(!text.contains("/home/secret"));
        for forbidden in [
            "\"save_root\":",
            "\"reference\":",
            "\"local_path\":",
            "\"command\":",
            "\"manifest_path\":",
        ] {
            assert!(!text.contains(forbidden), "leaked key {forbidden}");
        }
    }

    #[test]
    fn generated_artwork_is_bounded_svg() {
        let (mime, bytes) = artwork("space-game", Some("Space Game"), None, "").unwrap();
        assert_eq!(mime, "image/svg+xml");
        let svg = String::from_utf8(bytes).unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("Space Game"));
        assert!(svg.contains(">SG<"));
        assert!(artwork("../escape", Some("x"), None, "").is_err());
        assert!(artwork("space-game", Some("x"), Some("../secret"), "").is_err());
    }

    #[test]
    fn library_view_filters_search_aliases_counts_and_empty_states() {
        let mut library = json!({
            "titles": [
                {"id": "house-party", "title": "House Party", "installed": true, "owned": true, "ready": true, "aliases": ["itch-house-party", "game_manifest/house-party"]},
                {"id": "steam-281990", "title": "Stellaris", "installed": true, "owned": true, "ready": false, "aliases": []},
                {"id": "steam-233150", "title": "LUFTRAUSERS", "installed": false, "owned": true, "ready": false, "aliases": []},
                {"id": "managed-app", "title": "Minecraft Java 1.8.9", "installed": true, "owned": false, "ready": false, "aliases": []}
            ]
        });
        attach_library_view(&mut library, "", "all");
        let view = &library["view"];
        assert_eq!(view["total_count"], 4);
        assert_eq!(view["visible_count"], 4);
        assert_eq!(view["filters"][0]["count"], 4);
        assert_eq!(view["filters"][1]["count"], 3);
        assert_eq!(view["filters"][2]["count"], 1);
        assert_eq!(view["filters"][3]["count"], 1);
        assert_eq!(view["titles"].as_array().unwrap().len(), 4);
        assert_eq!(view["titles"][0]["library_href"], "/title/house-party");
        // Canonical full list and artwork payload are untouched.
        assert_eq!(library["titles"].as_array().unwrap().len(), 4);

        attach_library_view(&mut library, "itch-house-party", "all");
        let view = &library["view"];
        assert_eq!(view["visible_count"], 1);
        assert_eq!(view["titles"][0]["id"], "house-party");
        assert_eq!(
            view["titles"][0]["library_href"],
            "/title/house-party?q=itch-house-party"
        );
        assert_eq!(view["query_present"], true);
        assert_eq!(view["clear_search_href"], "/");

        attach_library_view(&mut library, "stellar", "ready");
        assert_eq!(library["view"]["visible_count"], 0);
        assert_eq!(library["view"]["no_matches"], true);
        assert!(
            library["view"]["empty_message"]
                .as_str()
                .unwrap()
                .contains("Ready to Play")
        );
        assert_eq!(
            library["view"]["filters"][2]["href"],
            "/?filter=ready&q=stellar"
        );
        assert_eq!(library["view"]["filters"][2]["active"], true);

        attach_library_view(&mut library, "", "owned-uninstalled");
        assert_eq!(library["view"]["visible_count"], 1);
        assert_eq!(library["view"]["titles"][0]["id"], "steam-233150");
        assert_eq!(
            library["view"]["titles"][0]["library_href"],
            "/title/steam-233150?filter=owned-uninstalled"
        );

        attach_library_view(&mut library, "not a title", "installed");
        assert_eq!(library["view"]["visible_count"], 0);
        assert!(
            library["view"]["empty_message"]
                .as_str()
                .unwrap()
                .contains("not a title")
        );
        assert_eq!(library["view"]["clear_search_href"], "/?filter=installed");
        assert_eq!(library["view"]["all_href"], "/");
        assert_eq!(
            return_to_library_url("house party", "installed"),
            "/?filter=installed&q=house%20party"
        );
        assert_eq!(return_to_library_url("", "all"), "/");
        // Unknown filter is normalized safely to all.
        attach_library_view(&mut library, "", "bogus");
        assert_eq!(library["view"]["filter"], "all");
        assert_eq!(library["view"]["visible_count"], 4);
    }
}

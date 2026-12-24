//! Tiny local web surface for manifest-declared static Spores.
//!
//! This is deliberately not the HTTP component gateway. It is the static
//! `[[surfaces]] kind = "web"` path: a package ships `web/index.html` and its
//! assets, the host serves them on a loopback listener, and `loamd` publishes
//! the matching Mycelium service lease.
//!
//! A package may also declare `[web] vfs_root = "notes"`. That gives its static
//! page a small JSON API over the host workspace, bounded to that prefix. The
//! page still has no ambient filesystem: it can only name paths the host
//! resolves under the declared root.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, RwLock},
};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::spore::{Anycast, Surface, SurfaceKind, Ui, Web};

#[cfg(feature = "vfs")]
use fungos_vfs::{Expect, NodeRole, Vfs, normalize_path};

#[derive(Debug, Clone)]
pub struct StaticSurface {
    pub package: PathBuf,
    pub spore_id: String,
    pub version: String,
    pub anycast: Anycast,
    pub entry: PathBuf,
    pub name: String,
    pub kind: String,
    pub ttl_secs: u64,
    pub web: Option<Web>,
    pub writable: bool,
    /// This surface may read the canonical library Records book.
    pub read_records: bool,
    /// This surface may read the workspace VFS (including artwork).
    pub read_vfs: bool,
    /// This surface may read the installed-Spore catalog and launch surfaces.
    pub spore_catalog: bool,
    /// This surface may call the local live-image eval/status bridge.
    pub image_bridge: bool,
}

/// Host-owned inputs shared by the web listener. The Spore manifest names the
/// grant, never a host path.
#[derive(Debug, Clone, Default)]
pub struct WebContext {
    pub roots: Vec<PathBuf>,
    pub records: Option<crate::command::RecordsBinding>,
    pub session_root: Option<PathBuf>,
    pub soil_root: Option<PathBuf>,
    pub soil_lang: Option<PathBuf>,
    pub arcade_lifecycle: Option<Arc<crate::arcade_lifecycle::ArcadeLifecycleHub>>,
    #[cfg(feature = "wt")]
    pub arcade_stream: Option<Arc<crate::arcade_stream::ArcadeStreamHub>>,
}

/// Find static web surfaces in a set of package roots.
///
/// `spore.soil` wins when a package carries both forms: it is the source
/// manifest the author edits, and a lease should follow the file being edited.
/// `spore.toml` remains the installed-package form.
pub fn discover(roots: &[PathBuf]) -> Result<Vec<StaticSurface>> {
    let mut found = Vec::new();
    for root in roots {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let package = entry.path();
            if !package.is_dir() {
                continue;
            }
            // One loader for source and installed packages. A surface is a
            // routing fact; it does not need a second manifest dialect.
            let Ok(manifest) = crate::spore::load_source(&package) else {
                continue;
            };
            let Some(anycast) = manifest.anycast.clone() else {
                continue;
            };
            let writable = manifest.grants.contains_key("soil:vfs-mut");
            let read_records = manifest.grants.contains_key("soil:records");
            let read_vfs = manifest.grants.contains_key("soil:vfs");
            let spore_catalog = has_spore_catalog(&manifest.grants);
            let image_bridge = manifest.grants.contains_key("loam:image");
            if let Some(surface) = static_surface(
                &package,
                manifest.spore.id,
                manifest.spore.version,
                anycast,
                &manifest.surfaces,
                manifest.ui.as_ref(),
                manifest.web,
                writable,
                read_records,
                read_vfs,
                spore_catalog,
                image_bridge,
            ) {
                found.push(surface);
            }
        }
    }
    found.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(found)
}

#[allow(clippy::too_many_arguments)]
fn static_surface(
    package: &Path,
    spore_id: String,
    version: String,
    anycast: Anycast,
    surfaces: &[Surface],
    ui: Option<&Ui>,
    web: Option<Web>,
    writable: bool,
    read_records: bool,
    read_vfs: bool,
    spore_catalog: bool,
    image_bridge: bool,
) -> Option<StaticSurface> {
    let surface = surfaces
        .iter()
        .find(|surface| surface.kind == SurfaceKind::Web)?;
    let entry = package.join(surface.entry(ui)?);
    if !entry.is_file() {
        return None;
    }
    Some(StaticSurface {
        package: package.to_path_buf(),
        spore_id,
        version,
        name: anycast.name.clone(),
        kind: anycast.kind.clone(),
        ttl_secs: anycast.ttl_secs,
        anycast,
        entry,
        web: web.filter(|web| {
            !web.vfs_root.contains("..")
                && web
                    .template
                    .as_deref()
                    .is_none_or(|path| !path.contains("..") && !path.starts_with('/'))
        }),
        writable,
        read_records,
        read_vfs,
        spore_catalog,
        image_bridge,
    })
}

/// Host operations a browser surface may call without importing WIT.
///
/// The launcher is HTML/CSS/JS, so it cannot call `soil:spore/catalog` itself.
/// This is the same catalog and launch policy over JSON: one host
/// implementation, two transports.
#[derive(Debug, Deserialize)]
struct ImageEvalRequest {
    id: String,
    source: String,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    expect: Option<u64>,
}

pub trait SporeApi: Send + Sync {
    fn entries(&self) -> std::result::Result<Value, String>;
    fn launch(&self, id: &str, surface: &str, native: bool) -> std::result::Result<Value, String>;
    fn running(&self) -> std::result::Result<Value, String>;
    fn stop(&self, id: &str) -> std::result::Result<Value, String>;
    fn image_eval(
        &self,
        id: &str,
        source: &str,
        actor: Option<&str>,
        expect: Option<u64>,
    ) -> std::result::Result<Value, String>;
    fn image_status(&self, id: &str) -> std::result::Result<Value, String>;
}

/// Serve one or more static surfaces. The first surface is the fallback when
/// the request Host does not name a package.
///
/// The surface list is shared rather than captured so an install can add a
/// Spore without restarting the listener.
pub fn serve(
    surfaces: Arc<RwLock<Vec<StaticSurface>>>,
    api: Arc<dyn SporeApi>,
    context: Arc<WebContext>,
    listener: TcpListener,
) -> Result<()> {
    loop {
        let (mut stream, _) = listener.accept()?;
        let sites = sites(&surfaces.read().expect("web surface lock poisoned"));
        let api = Arc::clone(&api);
        let context = Arc::clone(&context);
        std::thread::spawn(move || {
            if sites.is_empty() {
                let _ = respond(
                    &mut stream,
                    503,
                    "text/plain",
                    b"no web surfaces are installed\n",
                    None,
                );
                return;
            }
            let _ = handle(stream, &sites, &api, &context);
        });
    }
}

fn has_spore_catalog(grants: &std::collections::BTreeMap<String, String>) -> bool {
    grants.contains_key("soil:spore") || grants.contains_key("soil:spore.catalog")
}

fn sites(surfaces: &[StaticSurface]) -> Vec<(StaticSurface, PathBuf)> {
    surfaces
        .iter()
        .map(|surface| {
            let root = surface
                .entry
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| surface.package.clone());
            (surface.clone(), root)
        })
        .collect()
}

fn handle(
    mut stream: TcpStream,
    sites: &[(StaticSurface, PathBuf)],
    api: &Arc<dyn SporeApi>,
    context: &Arc<WebContext>,
) -> Result<()> {
    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    let origin = request.headers.get("origin").map(String::as_str);
    // The local listener sees the frontdoor's upstream Host, not the browser's.
    // A gateway forwards the original name in `x-forwarded-host`; prefer it so
    // several web Spores can share one listener.
    let host = request
        .headers
        .get("x-forwarded-host")
        .or_else(|| request.headers.get("host"))
        .map(|host| host.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let (site, root) = sites
        .iter()
        .find(|(site, _)| {
            host == format!("{}.myc", site.name) || host.starts_with(&format!("{}.", site.name))
        })
        .or_else(|| sites.first())
        .expect("sites is non-empty");

    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((&request.target, ""));
    if path == "/api/image/eval" || path == "/api/image/status" {
        if !site.image_bridge {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface has no loam:image grant"}"#,
                origin,
            );
        }
        match (request.method.as_str(), path) {
            ("POST", "/api/image/eval") => {
                let parsed = serde_json::from_slice::<ImageEvalRequest>(&request.body);
                let response = match parsed {
                    Ok(input) => match api.image_eval(
                        &input.id,
                        &input.source,
                        input.actor.as_deref(),
                        input.expect,
                    ) {
                        Ok(data) => json!({ "ok": true, "data": data }),
                        Err(message) => json!({ "ok": false, "error": message }),
                    },
                    Err(error) => {
                        json!({ "ok": false, "error": format!("invalid image eval request: {error}") })
                    }
                };
                let status = if response["ok"] == true { 200 } else { 400 };
                return json_response(&mut stream, status, &response, origin);
            }
            ("GET", "/api/image/status") => {
                let id = query_value(query, "id").unwrap_or_default();
                if id.is_empty() {
                    return json_response(
                        &mut stream,
                        400,
                        &json!({"ok": false, "error": "image status needs ?id="}),
                        origin,
                    );
                }
                let response = match api.image_status(&id) {
                    Ok(data) => json!({"ok": true, "data": data}),
                    Err(message) => json!({"ok": false, "error": message}),
                };
                let status = if response["ok"] == true { 200 } else { 400 };
                return json_response(&mut stream, status, &response, origin);
            }
            _ => {
                return respond(
                    &mut stream,
                    405,
                    "application/json",
                    br#"{"error":"method not allowed"}"#,
                    origin,
                );
            }
        }
    }
    if path == "/api/spore" || path.starts_with("/api/spore/") {
        if !site.spore_catalog {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface has no soil:spore.catalog grant"}"#,
                origin,
            );
        }
        return spore_api(&request, path, api, origin, &mut stream);
    }
    if path == "/api/vfs" || path.starts_with("/api/vfs/") {
        return vfs_api(
            site,
            &request.method,
            path,
            query,
            &request,
            origin,
            &mut stream,
        );
    }
    if path == "/api/acquisition" || path.starts_with("/api/acquisition/") {
        if site.spore_id != "dev.fungos.acquisition" || !site.read_vfs || !site.writable {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface is not the acquisition Spore or lacks soil:vfs grants"}"#,
                origin,
            );
        }
        let content_type = request
            .headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("");
        let (status, value) = crate::acquisition::api(
            &site.package,
            &request.method,
            path,
            query,
            &request.body,
            content_type,
        );
        return json_response(&mut stream, status, &value, origin);
    }
    if path == "/api/arcade/library" || path.starts_with("/api/arcade/artwork/") {
        if !site.read_records || !site.read_vfs {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface has no soil:records and soil:vfs grants"}"#,
                origin,
            );
        }
        if !matches!(request.method.as_str(), "GET" | "HEAD") {
            return respond(
                &mut stream,
                405,
                "text/plain",
                b"method not allowed",
                origin,
            );
        }
        if path == "/api/arcade/library" {
            let vfs_prefix = site
                .web
                .as_ref()
                .map(|web| web.vfs_root.as_str())
                .unwrap_or_default();
            let library = crate::arcade_library::build(
                &context.roots,
                &crate::arcade_library::Sources {
                    records: context.records.clone(),
                    session_root: context.session_root.clone(),
                },
                vfs_prefix,
            );
            return json_response(&mut stream, 200, &library, origin);
        }
        let vfs_prefix = site
            .web
            .as_ref()
            .map(|web| web.vfs_root.as_str())
            .unwrap_or_default();
        let (title, requested_path) = crate::arcade_library::parse_artwork_query(query);
        if let Some(hex) = crate::arcade_art::cid_from_path(path) {
            return match crate::arcade_art::read_cid_asset(vfs_prefix, hex) {
                Some((mime, bytes)) => respond_immutable(
                    &mut stream,
                    200,
                    &mime,
                    if request.method == "HEAD" {
                        b""
                    } else {
                        &bytes
                    },
                    origin,
                ),
                None => json_response(
                    &mut stream,
                    404,
                    &json!({"error": "artwork CID is not cached in the canonical VFS"}),
                    origin,
                ),
            };
        }
        if let Some(id) = crate::arcade_art::manifest_id_from_path(path) {
            let store = if id.starts_with("steam-") {
                Some("steam")
            } else {
                Some("standalone")
            };
            let appid = id.strip_prefix("steam-");
            return match crate::arcade_art::ensure_manifest(
                vfs_prefix,
                id,
                title.as_deref(),
                store,
                appid,
            ) {
                Ok(manifest) => json_response(&mut stream, 200, &manifest, origin),
                Err(error) => json_response(
                    &mut stream,
                    404,
                    &json!({"error": error, "fallback": "generated-monogram-only-when-official-art-missing"}),
                    origin,
                ),
            };
        }
        if let Some((id, role, variant)) = crate::arcade_art::variant_from_path(path) {
            let store = if id.starts_with("steam-") {
                Some("steam")
            } else {
                Some("standalone")
            };
            let appid = id.strip_prefix("steam-");
            let _ =
                crate::arcade_art::ensure_manifest(vfs_prefix, id, title.as_deref(), store, appid);
            if let Some((mime, bytes)) =
                crate::arcade_art::read_variant_for_request(vfs_prefix, id, role, variant, None)
            {
                return respond_immutable(
                    &mut stream,
                    200,
                    &mime,
                    if request.method == "HEAD" {
                        b""
                    } else {
                        &bytes
                    },
                    origin,
                );
            }
            return match crate::arcade_library::artwork(
                id,
                title.as_deref(),
                Some("__official_artwork_missing__"),
                vfs_prefix,
            ) {
                Ok((mime, bytes)) => respond(
                    &mut stream,
                    200,
                    &mime,
                    if request.method == "HEAD" {
                        b""
                    } else {
                        &bytes
                    },
                    origin,
                ),
                Err(error) => json_response(&mut stream, 404, &json!({"error": error}), origin),
            };
        }
        let Some(id) = crate::arcade_library::safe_query_id_from_path(path) else {
            return json_response(
                &mut stream,
                400,
                &json!({"error": "invalid artwork id"}),
                origin,
            );
        };
        return match crate::arcade_library::artwork(
            id,
            title.as_deref(),
            requested_path.as_deref(),
            vfs_prefix,
        ) {
            Ok((mime, bytes)) => respond(
                &mut stream,
                200,
                &mime,
                if request.method == "HEAD" {
                    b""
                } else {
                    &bytes
                },
                origin,
            ),
            Err(error) => json_response(&mut stream, 404, &json!({"error": error}), origin),
        };
    }
    if path == "/api/arcade/sessions" || path.starts_with("/api/arcade/session/") {
        if !site.read_records || !site.read_vfs {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface has no soil:records and soil:vfs grants"}"#,
                origin,
            );
        }
        let Some(hub) = context.arcade_lifecycle.as_ref() else {
            return json_response(
                &mut stream,
                503,
                &json!({"error": "arcade lifecycle runtime is not configured"}),
                origin,
            );
        };
        let library = arcade_library_build(site, context);
        let (title_id, requested_session) = if path == "/api/arcade/session/play"
            || path == "/api/arcade/session/detach"
            || path == "/api/arcade/session/quit"
        {
            if request.method != "POST" {
                return respond(
                    &mut stream,
                    405,
                    "text/plain",
                    b"method not allowed",
                    origin,
                );
            }
            let body = serde_json::from_slice::<Value>(&request.body).unwrap_or(Value::Null);
            (
                body.get("title_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                body.get("session_id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            )
        } else {
            (query_value(query, "title"), None)
        };
        match (request.method.as_str(), path) {
            ("GET", "/api/arcade/sessions") | ("POST", "/api/arcade/session/reconcile") => {
                return json_response(
                    &mut stream,
                    200,
                    &hub.status(&library, title_id.as_deref()),
                    origin,
                );
            }
            ("POST", "/api/arcade/session/play") => {
                let Some(title_id) = title_id.filter(|value| !value.is_empty()) else {
                    return json_response(
                        &mut stream,
                        400,
                        &json!({"ok": false, "error": "title_id is required"}),
                        origin,
                    );
                };
                return json_response(&mut stream, 200, &hub.play(&library, &title_id), origin);
            }
            ("POST", "/api/arcade/session/detach") => {
                let Some(session_id) = requested_session else {
                    return json_response(
                        &mut stream,
                        400,
                        &json!({"ok": false, "error": "session_id is required"}),
                        origin,
                    );
                };
                return match hub.detach(&session_id) {
                    Ok(value) => json_response(&mut stream, 200, &value, origin),
                    Err(error) => json_response(
                        &mut stream,
                        404,
                        &json!({"ok": false, "error": error}),
                        origin,
                    ),
                };
            }
            ("POST", "/api/arcade/session/quit") => {
                let Some(session_id) = requested_session else {
                    return json_response(
                        &mut stream,
                        400,
                        &json!({"ok": false, "error": "session_id is required"}),
                        origin,
                    );
                };
                return match hub.quit(&session_id) {
                    Ok(value) => json_response(&mut stream, 200, &value, origin),
                    Err(error) => json_response(
                        &mut stream,
                        404,
                        &json!({"ok": false, "error": error}),
                        origin,
                    ),
                };
            }
            _ => {
                return json_response(
                    &mut stream,
                    404,
                    &json!({"error": "unknown arcade session route"}),
                    origin,
                );
            }
        }
    }
    if request.method == "POST" && path.starts_with("/title/") {
        let Ok(hub) = context
            .arcade_lifecycle
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("no arcade lifecycle hub"))
        else {
            return respond(
                &mut stream,
                503,
                "text/plain; charset=utf-8",
                b"arcade lifecycle runtime is not configured\n",
                origin,
            );
        };
        let mut parts = path.trim_start_matches("/title/").split('/');
        let title_id = parts.next().unwrap_or_default();
        let action = parts.next().unwrap_or_default();
        if !crate::arcade_art::safe_id(title_id) || parts.next().is_some() {
            return respond(
                &mut stream,
                404,
                "text/plain; charset=utf-8",
                b"not found",
                origin,
            );
        }
        let library = arcade_library_build(site, context);
        let body_text = String::from_utf8_lossy(&request.body);
        match action {
            "play" => {
                let _ = hub.play(&library, title_id);
            }
            "detach" => {
                if let Some(session_id) = query_value(&body_text, "session_id") {
                    let _ = hub.detach(&session_id);
                }
            }
            "quit" => {
                if let Some(session_id) = query_value(&body_text, "session_id") {
                    let _ = hub.quit(&session_id);
                }
            }
            _ => {
                return respond(
                    &mut stream,
                    404,
                    "text/plain; charset=utf-8",
                    b"not found",
                    origin,
                );
            }
        }
        return respond_redirect(&mut stream, &format!("/title/{title_id}"), origin);
    }
    if path == "/api/arcade/stream/session" || path == "/api/arcade/stream/status" {
        if !site.read_records || !site.read_vfs {
            return respond(
                &mut stream,
                403,
                "application/json",
                br#"{"error":"this surface has no soil:records and soil:vfs grants"}"#,
                origin,
            );
        }
        #[cfg(feature = "wt")]
        {
            let Some(hub) = context.arcade_stream.as_ref() else {
                return json_response(
                    &mut stream,
                    503,
                    &json!({"error": "arcade streaming edge is not configured"}),
                    origin,
                );
            };
            if path == "/api/arcade/stream/status" {
                if request.method != "GET" {
                    return respond(
                        &mut stream,
                        405,
                        "text/plain",
                        b"method not allowed",
                        origin,
                    );
                }
                let session = crate::arcade_stream::status_query_value(query).unwrap_or_default();
                return match hub.status(&session) {
                    Some(status) => json_response(&mut stream, 200, &status, origin),
                    None => json_response(
                        &mut stream,
                        404,
                        &json!({"error": "unknown stream session", "denied_attempts": hub.denied_attempts()}),
                        origin,
                    ),
                };
            }
            if request.method != "POST" {
                return respond(
                    &mut stream,
                    405,
                    "text/plain",
                    b"method not allowed",
                    origin,
                );
            }
            return match hub.issue_session("test-pattern") {
                Ok(descriptor) => json_response(&mut stream, 200, &descriptor, origin),
                Err(error) => json_response(&mut stream, 500, &json!({"error": error}), origin),
            };
        }
        #[cfg(not(feature = "wt"))]
        return json_response(
            &mut stream,
            503,
            &json!({"error": "loam was built without the wt feature"}),
            origin,
        );
    }
    if site.spore_id == "dev.fungos.acquisition"
        && request.method == "POST"
        && (path == "/acquisition/add"
            || path == "/acquisition/torrent"
            || path == "/acquisition/start_pending"
            || path.starts_with("/acquisition/job/"))
    {
        if !site.read_vfs || !site.writable {
            return respond(
                &mut stream,
                403,
                "text/plain; charset=utf-8",
                b"acquisition surface lacks soil:vfs grants\n",
                origin,
            );
        }
        let query = crate::acquisition::form_action(&site.package, path, &request.body);
        return respond_redirect(&mut stream, &format!("/?{query}"), origin);
    }
    if request.method == "OPTIONS" {
        return respond(&mut stream, 204, "text/plain", b"", origin);
    }
    if !matches!(request.method.as_str(), "GET" | "HEAD") {
        return respond(
            &mut stream,
            405,
            "text/plain",
            b"method not allowed",
            origin,
        );
    }

    if site.spore_id == "dev.fungos.acquisition"
        && (path == "/" || path == "/stream" || path.starts_with("/job/"))
        && let Some(template) = site.web.as_ref().and_then(|web| web.template.as_deref())
    {
        let selected = path
            .strip_prefix("/job/")
            .map(|value| value.trim_matches('/').split('/').next().unwrap_or(""));
        let projection = crate::acquisition::projection(&site.package, query, selected);
        return match render_template(site, template, context, &projection) {
            Ok(html) => respond_html(
                &mut stream,
                200,
                if request.method == "HEAD" {
                    b""
                } else {
                    html.as_bytes()
                },
                origin,
                None,
            ),
            Err(error) => {
                eprintln!("loamd: acquisition template {}: {error}", site.name);
                respond(
                    &mut stream,
                    500,
                    "text/plain; charset=utf-8",
                    b"acquisition template unavailable\n",
                    origin,
                )
            }
        };
    }
    if (path == "/" || path == "/stream" || path.starts_with("/title/"))
        && let Some(template) = site.web.as_ref().and_then(|web| web.template.as_deref())
    {
        let mut library = arcade_library_build(site, context);
        if path == "/stream" {
            library["page"] = json!("stream");
        } else if let Some(selected) = path.strip_prefix("/title/") {
            let selected = selected.trim_matches('/').split('/').next().unwrap_or("");
            library["page"] = json!("detail");
            library["selected_id"] = json!(if crate::arcade_art::safe_id(selected) {
                selected
            } else {
                ""
            });
            let query_text = query_value(query, "q").unwrap_or_default();
            let filter = query_value(query, "filter").unwrap_or_default();
            library["return_to_library"] = json!(crate::arcade_library::return_to_library_url(
                &query_text,
                &filter
            ));
        } else if path == "/" {
            let query_text = query_value(query, "q").unwrap_or_default();
            let filter = query_value(query, "filter").unwrap_or_default();
            crate::arcade_library::attach_library_view(&mut library, &query_text, &filter);
        }
        if let Some(hub) = context.arcade_lifecycle.as_ref() {
            library["arcade_lifecycle"] = hub.projection(&library);
        }
        let refresh_url = if path.starts_with("/title/") {
            library
                .get("selected_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .and_then(|id| {
                    let status = library
                        .pointer(&format!("/arcade_lifecycle/by_title/{id}/status"))
                        .and_then(Value::as_str)?;
                    matches!(
                        status,
                        "starting" | "waiting-for-frame" | "stopping" | "cleanup-pending"
                    )
                    .then(|| format!("/title/{id}"))
                })
        } else {
            None
        };
        return match render_template(site, template, context, &library) {
            Ok(html) => respond_html(
                &mut stream,
                200,
                if request.method == "HEAD" {
                    b""
                } else {
                    html.as_bytes()
                },
                origin,
                refresh_url.as_deref(),
            ),
            Err(error) => {
                eprintln!("loamd: web template {}: {error}", site.name);
                respond(
                    &mut stream,
                    500,
                    "text/plain; charset=utf-8",
                    b"library template unavailable\n",
                    origin,
                )
            }
        };
    }
    let mut relative = path.trim_start_matches('/');
    if relative.is_empty() {
        // The surface entry is the page at `/`; a package may name a file other
        // than index.html. Assets still resolve from the entry's directory.
        relative = site
            .entry
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("index.html");
    }
    if relative.split('/').any(|part| part == ".." || part == ".") {
        return respond(&mut stream, 400, "text/plain", b"invalid path", origin);
    }
    let file = root.join(relative);
    match fs::read(&file) {
        Ok(bytes) => {
            let mime = media_type(&file);
            respond(
                &mut stream,
                200,
                mime,
                if request.method == "HEAD" {
                    b""
                } else {
                    &bytes
                },
                origin,
            )
        }
        Err(_) => respond(&mut stream, 404, "text/plain", b"not found", origin),
    }
}

fn render_template(
    site: &StaticSurface,
    template: &str,
    context: &WebContext,
    payload: &Value,
) -> std::result::Result<String, String> {
    let template_path = site.package.join(template);
    if !template_path.is_file() {
        return Err(format!("missing template {}", template_path.display()));
    }
    let soil_root = context
        .soil_root
        .clone()
        .or_else(|| std::env::var_os("SOIL_ROOT").map(PathBuf::from))
        .ok_or_else(|| "SOIL_ROOT is not configured".to_owned())?;
    let soil_lang = context
        .soil_lang
        .clone()
        .or_else(|| std::env::var_os("SOIL_LANG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("soil-lang"));
    let prelude = soil_root.join("core/prelude.soil");
    let ui = soil_root.join("core/ui.soil");
    let cli = soil_root.join("std/bindings/wasi-cli.soil");
    for path in [&prelude, &ui, &cli] {
        if !path.is_file() {
            return Err(format!("Soil input missing: {}", path.display()));
        }
    }
    let json = serde_json::to_string(payload).map_err(|error| error.to_string())?;
    let mut command = Command::new(&soil_lang);
    command
        .arg("--prelude")
        .arg(&prelude)
        .arg(&ui)
        .arg(&cli)
        .arg(&template_path)
        .arg("--");
    // Linux caps a single argv string at 128 KiB. Split the projection into
    // UTF-8-safe chunks and let the template join them, so richer library
    // payloads do not fail with E2BIG.
    const CHUNK: usize = 64 * 1024;
    let mut start = 0usize;
    while start < json.len() {
        let mut end = (start + CHUNK).min(json.len());
        while end > start && !json.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = (start + 4).min(json.len());
            while end < json.len() && !json.is_char_boundary(end) {
                end += 1;
            }
        }
        command.arg(&json[start..end]);
        start = end;
    }
    let output = command
        .output()
        .map_err(|error| format!("run {}: {error}", soil_lang.display()))?;
    if !output.status.success() {
        return Err(format!(
            "soil-lang failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("soil output is not UTF-8: {error}"))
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

pub(crate) fn query_value_pub(query: &str, name: &str) -> Option<String> {
    query_value(query, name)
}

#[derive(Deserialize)]
struct LaunchRequest {
    id: String,
    #[serde(default)]
    surface: String,
    #[serde(default)]
    native: bool,
}

#[derive(Deserialize)]
struct StopRequest {
    id: String,
}

fn spore_api(
    request: &Request,
    path: &str,
    api: &Arc<dyn SporeApi>,
    origin: Option<&str>,
    stream: &mut TcpStream,
) -> Result<()> {
    let result = match (request.method.as_str(), path) {
        ("GET", "/api/spore/entries") => api.entries(),
        ("GET", "/api/spore/running") => api.running(),
        ("POST", "/api/spore/launch") => serde_json::from_slice::<LaunchRequest>(&request.body)
            .map_err(|error| format!("invalid launch request: {error}"))
            .and_then(|launch| api.launch(&launch.id, &launch.surface, launch.native)),
        ("POST", "/api/spore/stop") => serde_json::from_slice::<StopRequest>(&request.body)
            .map_err(|error| format!("invalid stop request: {error}"))
            .and_then(|stop| api.stop(&stop.id)),
        _ => return respond(stream, 404, "text/plain", b"unknown spore route", origin),
    };
    let (status, value) = match result {
        Ok(value) => (200, value),
        Err(error) => (400, json!({ "error": error })),
    };
    let body = serde_json::to_vec(&value)?;
    respond(stream, status, "application/json", &body, origin)
}

#[allow(clippy::too_many_arguments)]
fn vfs_api(
    site: &StaticSurface,
    method: &str,
    path: &str,
    query: &str,
    request: &Request,
    origin: Option<&str>,
    stream: &mut TcpStream,
) -> Result<()> {
    let Some(web) = site.web.as_ref() else {
        return respond(
            stream,
            404,
            "application/json",
            b"{\"error\":\"no vfs web grant\"}",
            origin,
        );
    };
    #[cfg(not(feature = "vfs"))]
    {
        let _ = (method, path, query, request, web);
        return respond(
            stream,
            501,
            "application/json",
            b"{\"error\":\"vfs feature is not built\"}",
            origin,
        );
    }
    #[cfg(feature = "vfs")]
    {
        if method == "OPTIONS" {
            return respond(stream, 204, "text/plain", b"", origin);
        }
        if path == "/api/vfs/roots" {
            return json_response(
                stream,
                200,
                &json!({"roots": configured_roots(), "active": active_root_id(query)}),
                origin,
            );
        }
        if path == "/api/vfs/desktops" {
            return json_response(
                stream,
                200,
                &json!({"desktops": configured_desktops(), "active": desktop_id(query, web)}),
                origin,
            );
        }
        let selected = active_root_id(query);
        let workspace = match workspace_for_root(selected.as_deref()) {
            Some(path) => path,
            None => {
                return json_response(stream, 400, &json!({"error": "unknown vfs root"}), origin);
            }
        };
        let mut vfs = match Vfs::open_with_role(&workspace, NodeRole::Full) {
            Ok(vfs) => vfs,
            Err(error) => {
                return json_response(stream, 500, &json!({"error": error.to_string()}), origin);
            }
        };
        let requested = query_value(query, "path").unwrap_or_default();
        let desktop = desktop_id(query, web);
        let desktop_root = match (desktop.is_empty(), web.vfs_root.is_empty()) {
            (true, _) => web.vfs_root.clone(),
            (false, true) => desktop.clone(),
            (false, false) => format!("{desktop}/{}", web.vfs_root),
        };
        if desktop.is_empty() && web.vfs_root.is_empty() {
            return json_response(
                stream,
                400,
                &json!({"error": "desktop is required for a workspace-root surface"}),
                origin,
            );
        }
        if web.vfs_root.is_empty()
            && !configured_desktops()
                .iter()
                .any(|item| item["id"].as_str() == Some(desktop.as_str()))
        {
            return json_response(stream, 400, &json!({"error": "unknown desktop"}), origin);
        }
        let Some(vfs_path) = scoped_path(&desktop_root, &requested) else {
            return json_response(
                stream,
                400,
                &json!({"error": "path escapes the web vfs root"}),
                origin,
            );
        };
        match (method, path) {
            ("GET", "/api/vfs/list") => {
                if !vfs_path.is_empty() && !vfs.is_directory(&vfs_path).unwrap_or(false) {
                    return json_response(
                        stream,
                        404,
                        &json!({"error": "not a directory"}),
                        origin,
                    );
                }
                let (entries, truncated) = match vfs_children(&vfs, &vfs_path, &desktop_root) {
                    Ok(children) => children,
                    Err(error) => {
                        return json_response(stream, 500, &json!({"error": error}), origin);
                    }
                };
                json_response(
                    stream,
                    200,
                    &json!({
                        "root": web.vfs_root,
                        "desktop": desktop,
                        "path": requested,
                        "entries": entries,
                        "truncated": truncated,
                    }),
                    origin,
                )
            }
            ("GET", "/api/vfs/read") => match vfs.get(&vfs_path) {
                Ok(bytes) => match String::from_utf8(bytes.clone()) {
                    Ok(text) => {
                        let entry = vfs.file(&vfs_path).ok().flatten();
                        json_response(
                            stream,
                            200,
                            &json!({
                                "path": vfs_path,
                                "text": text,
                                "size": bytes.len(),
                                "version": entry.as_ref().map(|entry| entry.version),
                                "media_type": entry.as_ref().map(|entry| entry.media_type.clone()),
                            }),
                            origin,
                        )
                    }
                    Err(_) => {
                        json_response(stream, 415, &json!({"error": "not utf-8 text"}), origin)
                    }
                },
                Err(error) => {
                    json_response(stream, 404, &json!({"error": error.to_string()}), origin)
                }
            },
            ("GET", "/api/vfs/raw") => match vfs.get(&vfs_path) {
                Ok(bytes) => {
                    let mime = vfs
                        .file(&vfs_path)
                        .ok()
                        .flatten()
                        .map(|entry| entry.media_type)
                        .unwrap_or_else(|| "application/octet-stream".into());
                    respond(stream, 200, &mime, &bytes, origin)
                }
                Err(error) => {
                    json_response(stream, 404, &json!({"error": error.to_string()}), origin)
                }
            },
            ("POST" | "PUT", "/api/vfs/mkdir") if site.writable => {
                if vfs_path.is_empty() || vfs_path == desktop_root {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "a folder path is required"}),
                        origin,
                    );
                }
                match vfs.mkdir(&vfs_path) {
                    Ok(()) => json_response(
                        stream,
                        200,
                        &json!({"created": vfs_path, "relative": relative_name(&vfs_path, &desktop_root)}),
                        origin,
                    ),
                    Err(error) => {
                        json_response(stream, 409, &json!({"error": error.to_string()}), origin)
                    }
                }
            }
            ("POST", "/api/vfs/copy") if site.writable => {
                let from = query_value(query, "from").unwrap_or_default();
                let to = query_value(query, "to").unwrap_or_default();
                let policy = query_value(query, "policy").unwrap_or_else(|| "fail".to_owned());
                let Some(from_path) = scoped_path(&desktop_root, &from) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "source escapes the web vfs root"}),
                        origin,
                    );
                };
                let Some(to_path) = scoped_path(&desktop_root, &to) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "target escapes the web vfs root"}),
                        origin,
                    );
                };
                if from_path.is_empty()
                    || to_path.is_empty()
                    || from_path == desktop_root
                    || to_path == desktop_root
                {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "source and target file paths are required"}),
                        origin,
                    );
                }
                match vfs_copy(&mut vfs, &from_path, &to_path, &policy) {
                    Ok(entry) => json_response(
                        stream,
                        200,
                        &json!({
                            "path": entry.path,
                            "relative": relative_name(&entry.path, &desktop_root),
                            "version": entry.version,
                            "content_id": entry.content_id.to_string(),
                        }),
                        origin,
                    ),
                    Err(error) => json_response(stream, 409, &json!({"error": error}), origin),
                }
            }
            ("POST", "/api/vfs/batch") if site.writable => {
                let body: Value = match serde_json::from_slice(&request.body) {
                    Ok(body) => body,
                    Err(error) => {
                        return json_response(
                            stream,
                            400,
                            &json!({"error": format!("invalid batch body: {error}")}),
                            origin,
                        );
                    }
                };
                let Some(id) = body.get("id").and_then(Value::as_str) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "batch id is required"}),
                        origin,
                    );
                };
                if id.is_empty()
                    || id.len() > 80
                    || !id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "batch id must be a bounded slug"}),
                        origin,
                    );
                }
                let receipt_name = format!(".files-audit/{id}.json");
                let Some(receipt_path) = scoped_path(&desktop_root, &receipt_name) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "invalid batch id"}),
                        origin,
                    );
                };
                if let Some(existing) = vfs
                    .file(&receipt_path)
                    .map_err(|error| error.to_string())
                    .ok()
                    .flatten()
                    && let Ok(bytes) = vfs.get(&existing.path)
                    && let Ok(receipt) = serde_json::from_slice::<Value>(&bytes)
                {
                    return json_response(
                        stream,
                        200,
                        &json!({"replayed": true, "receipt": receipt}),
                        origin,
                    );
                }
                let Some(operations) = body.get("operations").and_then(Value::as_array) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "operations are required"}),
                        origin,
                    );
                };
                if operations.is_empty() || operations.len() > 500 {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "batch needs 1..500 operations"}),
                        origin,
                    );
                }
                let policy = body.get("policy").and_then(Value::as_str).unwrap_or("fail");
                let mut results = Vec::with_capacity(operations.len());
                for operation in operations {
                    let kind = operation.get("kind").and_then(Value::as_str).unwrap_or("");
                    let from = operation.get("from").and_then(Value::as_str).unwrap_or("");
                    let to = operation.get("to").and_then(Value::as_str).unwrap_or("");
                    let Some(from_path) = scoped_path(&desktop_root, from) else {
                        results.push(json!({"ok": false, "kind": kind, "from": from, "to": to, "error": "source escapes the web vfs root"}));
                        continue;
                    };
                    let Some(to_path) = scoped_path(&desktop_root, to) else {
                        results.push(json!({"ok": false, "kind": kind, "from": from, "to": to, "error": "target escapes the web vfs root"}));
                        continue;
                    };
                    if to_path == desktop_root
                        || (kind != "mkdir"
                            && (from_path == desktop_root
                                || from_path.is_empty()
                                || to_path.is_empty()))
                    {
                        results.push(json!({"ok": false, "kind": kind, "from": from, "to": to, "error": "source and target are required"}));
                        continue;
                    }
                    let result = match kind {
                        "move" => vfs_move(&mut vfs, &from_path, &to_path, policy).map(|entry| json!({
                            "ok": true, "kind": kind, "from": from, "to": to,
                            "path": entry.path, "relative": relative_name(&entry.path, &desktop_root), "version": entry.version,
                        })),
                        "copy" => vfs_copy(&mut vfs, &from_path, &to_path, policy).map(|entry| json!({
                            "ok": true, "kind": kind, "from": from, "to": to,
                            "path": entry.path, "relative": relative_name(&entry.path, &desktop_root), "version": entry.version,
                            "content_id": entry.content_id.to_string(),
                        })),
                        "mkdir" => {
                            if vfs.is_directory(&to_path).unwrap_or(false) {
                                Ok(json!({
                                    "ok": true, "kind": kind, "to": to, "path": to_path,
                                    "relative": relative_name(&to_path, &desktop_root), "status": "exists",
                                }))
                            } else {
                                vfs.mkdir(&to_path).map(|_| json!({
                                    "ok": true, "kind": kind, "to": to, "path": to_path,
                                    "relative": relative_name(&to_path, &desktop_root),
                                })).map_err(|error| error.to_string())
                            }
                        }
                        _ => Err(format!("unknown operation kind {kind:?}")),
                    };
                    results.push(match result {
                        Ok(value) => value,
                        Err(error) => json!({"ok": false, "kind": kind, "from": from, "to": to, "error": error}),
                    });
                }
                let receipt = json!({
                    "schema": "fungos.files.audit.v1",
                    "id": id,
                    "desktop": desktop,
                    "at_ms": now_ms(),
                    "policy": policy,
                    "operations": operations,
                    "results": results,
                });
                let bytes = serde_json::to_vec_pretty(&receipt).map_err(anyhow::Error::msg)?;
                if let Err(error) = vfs.put(&receipt_path, &bytes, "application/json", Expect::Any)
                {
                    return json_response(
                        stream,
                        500,
                        &json!({"error": format!("audit receipt not written: {error}")}),
                        origin,
                    );
                }
                json_response(
                    stream,
                    200,
                    &json!({"replayed": false, "receipt": receipt}),
                    origin,
                )
            }
            ("POST", "/api/vfs/rename") if site.writable => {
                let from = query_value(query, "from").unwrap_or_default();
                let to = query_value(query, "to").unwrap_or_default();
                let Some(from_path) = scoped_path(&desktop_root, &from) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "source escapes the web vfs root"}),
                        origin,
                    );
                };
                let Some(to_path) = scoped_path(&desktop_root, &to) else {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "target escapes the web vfs root"}),
                        origin,
                    );
                };
                if from_path.is_empty()
                    || to_path.is_empty()
                    || from_path == desktop_root
                    || to_path == desktop_root
                {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "source and target file paths are required"}),
                        origin,
                    );
                }
                match vfs.rename(&from_path, &to_path) {
                    Ok(entry) => json_response(
                        stream,
                        200,
                        &json!({"path": entry.path, "relative": relative_name(&entry.path, &desktop_root), "version": entry.version}),
                        origin,
                    ),
                    Err(error) => {
                        json_response(stream, 409, &json!({"error": error.to_string()}), origin)
                    }
                }
            }
            ("PUT", "/api/vfs/write") if site.writable => {
                let expected = query_value(query, "expected_version")
                    .and_then(|value| value.parse().ok())
                    .map_or(Expect::Any, Expect::Version);
                let media_type = request
                    .headers
                    .get("content-type")
                    .map(String::as_str)
                    .unwrap_or("application/octet-stream");
                match vfs.put(&vfs_path, &request.body, media_type, expected) {
                    Ok(entry) => json_response(
                        stream,
                        200,
                        &json!({"path": entry.path, "version": entry.version, "size": entry.size, "media_type": entry.media_type}),
                        origin,
                    ),
                    Err(error) => {
                        json_response(stream, 409, &json!({"error": error.to_string()}), origin)
                    }
                }
            }
            ("DELETE", "/api/vfs/remove") if site.writable => match vfs.remove(&vfs_path) {
                Ok(()) => json_response(stream, 200, &json!({"removed": vfs_path}), origin),
                Err(error) => {
                    json_response(stream, 404, &json!({"error": error.to_string()}), origin)
                }
            },
            ("PUT" | "DELETE", _) => json_response(
                stream,
                403,
                &json!({"error": "web surface is read-only"}),
                origin,
            ),
            _ => json_response(stream, 404, &json!({"error": "unknown vfs api"}), origin),
        }
    }
}

#[cfg(feature = "vfs")]
fn relative_name(path: &str, scope: &str) -> String {
    path.strip_prefix(&format!("{}/", scope.trim_end_matches('/')))
        .unwrap_or(path)
        .trim_start_matches('/')
        .to_owned()
}

#[cfg(feature = "vfs")]
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[cfg(feature = "vfs")]
fn keep_both_name(path: &str, attempt: u32) -> String {
    let (stem, extension) = match path.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem, format!(".{extension}"))
        }
        _ => (path, String::new()),
    };
    format!("{stem} ({attempt}){extension}")
}

/// Resolve a destination under one explicit conflict policy. Replace is
/// deliberately absent: a browser action may not silently overwrite.
#[cfg(feature = "vfs")]
fn vfs_destination(vfs: &Vfs, target: &str, policy: &str) -> Result<String, String> {
    let occupied = vfs
        .file(target)
        .map_err(|error| error.to_string())?
        .is_some()
        || vfs.is_directory(target).unwrap_or(false);
    if !occupied {
        return Ok(target.to_owned());
    }
    match policy {
        "keep-both" => {
            for attempt in 1..=999 {
                let candidate = keep_both_name(target, attempt);
                let occupied = vfs
                    .file(&candidate)
                    .map_err(|error| error.to_string())?
                    .is_some()
                    || vfs.is_directory(&candidate).unwrap_or(false);
                if !occupied {
                    return Ok(candidate);
                }
            }
            Err("could not find a keep-both name".to_owned())
        }
        "replace" => Err("replace is not enabled; choose fail or keep-both".to_owned()),
        _ => Err("target already exists".to_owned()),
    }
}

#[cfg(feature = "vfs")]
fn vfs_copy(
    vfs: &mut Vfs,
    from: &str,
    to: &str,
    policy: &str,
) -> Result<fungos_vfs::FileEntry, String> {
    if vfs.is_directory(from).unwrap_or(false) {
        return Err("folder copy is not supported by this slice".to_owned());
    }
    let bytes = vfs.get(from).map_err(|error| error.to_string())?;
    let entry = vfs
        .file(from)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("source not found: {from}"))?;
    let target = vfs_destination(vfs, to, policy)?;
    vfs.put(&target, &bytes, &entry.media_type, Expect::Any)
        .map_err(|error| error.to_string())
}

#[cfg(feature = "vfs")]
fn vfs_move(
    vfs: &mut Vfs,
    from: &str,
    to: &str,
    policy: &str,
) -> Result<fungos_vfs::FileEntry, String> {
    if vfs.is_directory(from).unwrap_or(false) {
        return Err("folder move is not supported by this slice".to_owned());
    }
    let target = vfs_destination(vfs, to, policy)?;
    vfs.rename(from, &target).map_err(|error| error.to_string())
}

/// Collapse a VFS subtree into the immediate children a file browser needs.
///
/// `fungos_vfs::Vfs::list` is a prefix query: it returns every descendant, not
/// one directory's children. The host keeps the namespace as the only store and
/// derives the browser view here; it does not create a second index.
#[cfg(feature = "vfs")]
fn vfs_children(
    vfs: &Vfs,
    prefix: &str,
    desktop_root: &str,
) -> std::result::Result<(Vec<Value>, bool), String> {
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Child {
        directory: bool,
        size: u64,
        items: u64,
        file: Option<fungos_vfs::FileEntry>,
        updated_at_ms: i64,
    }

    let prefix_with = format!("{}/", prefix.trim_end_matches('/'));
    let relative_part = |path: &str| -> Option<String> {
        let relative = path
            .strip_prefix(&prefix_with)
            .or_else(|| (path == prefix).then_some(""))?
            .trim_start_matches('/');
        if relative.is_empty() {
            None
        } else {
            Some(relative.to_owned())
        }
    };

    let mut children: BTreeMap<String, Child> = BTreeMap::new();
    for entry in vfs.list(prefix).map_err(|error| error.to_string())? {
        let Some(relative) = relative_part(&entry.path) else {
            continue;
        };
        let Some((head, rest)) = relative.split_once('/') else {
            let child = children.entry(relative.clone()).or_default();
            child.size = entry.size;
            child.items = 1;
            child.updated_at_ms = entry.updated_at_ms;
            child.file = Some(entry);
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let child = children.entry(head.to_owned()).or_default();
        child.directory = true;
        child.size = child.size.saturating_add(entry.size);
        child.items = child.items.saturating_add(1);
        child.updated_at_ms = child.updated_at_ms.max(entry.updated_at_ms);
    }
    for directory in vfs.directories(prefix).map_err(|error| error.to_string())? {
        let Some(relative) = relative_part(&directory) else {
            continue;
        };
        let head = relative.split('/').next().unwrap_or_default();
        if head.is_empty() {
            continue;
        }
        children.entry(head.to_owned()).or_default().directory = true;
    }

    let truncated = children.len() > 5000;
    let mut entries = Vec::with_capacity(children.len().min(5000));
    for (name, child) in children.into_iter().take(5000) {
        let path = if prefix.trim_end_matches('/').is_empty() {
            name.clone()
        } else {
            format!("{}/{}", prefix.trim_end_matches('/'), name)
        };
        let relative = relative_name(&path, desktop_root);
        let Some(file) = child.file else {
            entries.push(json!({
                "path": path,
                "relative": relative,
                "name": name,
                "kind": "directory",
                "items": child.items,
                "size": child.size,
                "media_type": "inode/directory",
                "updated_at_ms": child.updated_at_ms,
                "version": null,
            }));
            continue;
        };
        entries.push(json!({
            "path": file.path,
            "relative": relative,
            "name": name,
            "kind": "file",
            "items": 1,
            "size": file.size,
            "media_type": file.media_type,
            "version": file.version,
            "updated_at_ms": file.updated_at_ms,
        }));
    }
    entries.sort_by(|left, right| {
        let left_dir = left["kind"] == "directory";
        let right_dir = right["kind"] == "directory";
        right_dir.cmp(&left_dir).then_with(|| {
            left["name"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .cmp(&right["name"].as_str().unwrap_or_default().to_lowercase())
        })
    });
    Ok((entries, truncated))
}

#[cfg(feature = "vfs")]
pub(crate) fn workspace_root() -> PathBuf {
    if let Some(path) = std::env::var_os("MYCELIUM_VFS_ROOT") {
        return PathBuf::from(path);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local/share/fungos/vfs")
}

#[cfg(feature = "vfs")]
fn scoped_path(scope: &str, requested: &str) -> Option<String> {
    let scope = scope.trim_matches('/');
    let requested = requested.trim_matches('/');
    let joined = match (scope.is_empty(), requested.is_empty()) {
        (true, _) => requested.to_owned(),
        (false, true) => scope.to_owned(),
        (false, false) => format!("{scope}/{requested}"),
    };
    let normalized = normalize_path(&joined).ok()?;
    if scope.is_empty() || normalized == scope || normalized.starts_with(&format!("{scope}/")) {
        Some(normalized)
    } else {
        None
    }
}

fn desktop_id(query: &str, web: &Web) -> String {
    let candidate = query_value(query, "desktop").unwrap_or_default();
    let candidate = candidate.trim_matches('/').to_owned();
    if !candidate.is_empty()
        && candidate
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return candidate;
    }
    if web.vfs_root.is_empty() {
        String::new()
    } else {
        "personal".to_owned()
    }
}

fn titlecase(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => value.to_owned(),
    }
}

#[cfg(feature = "vfs")]
fn configured_desktops() -> Vec<serde_json::Value> {
    let workspace = workspace_root();
    let Ok(mut vfs) = Vfs::open_with_role(&workspace, NodeRole::Full) else {
        return vec![];
    };
    let entries = vfs.list("").unwrap_or_default();
    let mut prefixes = std::collections::BTreeSet::new();
    for entry in entries {
        let Some((prefix, _)) = entry.path.split_once('/') else {
            continue;
        };
        if !prefix.is_empty() && !prefix.starts_with('.') {
            prefixes.insert(prefix.to_owned());
        }
    }
    let mut desktops = Vec::new();
    for prefix in prefixes {
        let metadata = vfs
            .get(&format!("{prefix}/desktop.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
        let name = metadata
            .as_ref()
            .and_then(|value| value["name"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| titlecase(&prefix));
        let kind = metadata
            .as_ref()
            .and_then(|value| value["kind"].as_str())
            .unwrap_or_else(|| {
                if prefix == "personal" {
                    "personal"
                } else {
                    "work"
                }
            });
        desktops.push(json!({
            "id": prefix,
            "name": name,
            "kind": kind,
            "path": format!("/{prefix}"),
        }));
    }
    desktops.sort_by(|left, right| {
        let left_id = left["id"].as_str().unwrap_or_default();
        let right_id = right["id"].as_str().unwrap_or_default();
        (left_id != "personal")
            .cmp(&(right_id != "personal"))
            .then_with(|| left_id.cmp(right_id))
    });
    desktops
}

fn active_root_id(query: &str) -> Option<String> {
    query_value(query, "root").filter(|root| !root.is_empty())
}

fn expand_tilde(value: &str) -> PathBuf {
    if value == "~" {
        return PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    }
    if let Some(rest) = value.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        return home.join(rest);
    }
    PathBuf::from(value)
}

fn configured_roots() -> Vec<serde_json::Value> {
    let default = workspace_root();
    let mut roots = vec![json!({
        "id": "vfs",
        "name": "VFS",
        "root": default,
        "mount": std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("fungOS"),
        "kind": "vfs",
    })];
    let directory = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".config/fungos/desktops");
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("toml") {
                continue;
            }
            let Ok(source) = fs::read_to_string(&path) else {
                continue;
            };
            let mut id = None;
            let mut name = None;
            let mut root = None;
            let mut mount = None;
            for line in source.lines() {
                let line = line.trim();
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                let value = value.trim().trim_matches('"').to_owned();
                match key.trim() {
                    "id" => id = Some(value),
                    "name" => name = Some(value),
                    "root" => root = Some(value),
                    "mount" => mount = Some(value),
                    _ => {}
                }
            }
            let (Some(id), Some(root)) = (id, root) else {
                continue;
            };
            if id == "vfs" || roots.iter().any(|root| root["id"] == id) {
                continue;
            }
            roots.push(json!({
                "id": id,
                "name": name.unwrap_or_else(|| id.clone()),
                "root": expand_tilde(&root),
                "mount": mount.map(|mount| expand_tilde(&mount)),
                "kind": "desktop",
            }));
        }
    }
    roots.sort_by(|left, right| {
        let left = left["id"].as_str().unwrap_or_default();
        let right = right["id"].as_str().unwrap_or_default();
        (left != "vfs")
            .cmp(&(right != "vfs"))
            .then_with(|| left.cmp(right))
    });
    roots
}

fn workspace_for_root(id: Option<&str>) -> Option<PathBuf> {
    let id = id.unwrap_or("vfs");
    configured_roots()
        .into_iter()
        .find(|root| root["id"] == id)
        .and_then(|root| root["root"].as_str().map(PathBuf::from))
}

fn percent_decode(value: &str) -> String {
    let mut out = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Request {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &mut TcpStream) -> Result<Option<Request>> {
    const MAX_HEAD: usize = 64 * 1024;
    const MAX_BODY: usize = 16 * 1024 * 1024;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
        if buffer.len() > MAX_HEAD {
            anyhow::bail!("request headers exceed {} bytes", MAX_HEAD);
        }
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let method = first.next().unwrap_or_default().to_owned();
    let target = first.next().unwrap_or("/").to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY {
        anyhow::bail!("request body exceeds {} bytes", MAX_BODY);
    }
    let mut body = buffer[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
    Ok(Some(Request {
        method,
        target,
        headers,
        body,
    }))
}

fn json_response(
    stream: &mut TcpStream,
    status: u16,
    body: &serde_json::Value,
    origin: Option<&str>,
) -> Result<()> {
    let bytes = serde_json::to_vec(body)?;
    respond(
        stream,
        status,
        "application/json; charset=utf-8",
        &bytes,
        origin,
    )
}

fn cors(origin: Option<&str>) -> String {
    let Some(origin) = origin else {
        return String::new();
    };
    let allowed = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .is_some_and(|host| host == "myc" || host.ends_with(".myc"));
    if allowed {
        format!(
            "Access-Control-Allow-Origin: {origin}\r\nAccess-Control-Allow-Methods: GET, PUT, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: content-type\r\nVary: Origin\r\n"
        )
    } else {
        String::new()
    }
}

fn arcade_library_build(site: &StaticSurface, context: &WebContext) -> Value {
    let vfs_prefix = site
        .web
        .as_ref()
        .map(|web| web.vfs_root.as_str())
        .unwrap_or_default();
    crate::arcade_library::build(
        &context.roots,
        &crate::arcade_library::Sources {
            records: context.records.clone(),
            session_root: context.session_root.clone(),
        },
        vfs_prefix,
    )
}

fn respond_redirect(stream: &mut TcpStream, location: &str, origin: Option<&str>) -> Result<()> {
    let head = format!(
        "HTTP/1.1 303 See Other\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\nCache-Control: no-cache\r\n{}X-Content-Type-Options: nosniff\r\n\r\n",
        cors(origin)
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn respond_html(
    stream: &mut TcpStream,
    status: u16,
    body: &[u8],
    origin: Option<&str>,
    refresh_url: Option<&str>,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        303 => "See Other",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let refresh = refresh_url
        .map(|url| format!("Refresh: 2; url={url}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-cache\r\n{refresh}{}X-Content-Type-Options: nosniff\r\n\r\n",
        body.len(),
        cors(origin)
    );
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn respond(
    stream: &mut TcpStream,
    status: u16,
    mime: &str,
    body: &[u8],
    origin: Option<&str>,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        415 => "Unsupported Media Type",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-cache\r\n{}X-Content-Type-Options: nosniff\r\n\r\n",
        body.len(),
        cors(origin)
    );
    stream.write_all(head.as_bytes())?;
    if status != 204 && !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn respond_immutable(
    stream: &mut TcpStream,
    status: u16,
    mime: &str,
    body: &[u8],
    origin: Option<&str>,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: public, max-age=31536000, immutable\r\n{}X-Content-Type-Options: nosniff\r\n\r\n",
        body.len(),
        cors(origin)
    );
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn media_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
    {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The lease endpoint's bind address is not a route; it is a local hint.
pub fn loopback_endpoint(listener: &TcpListener) -> Result<String> {
    let addr = listener.local_addr().context("web listener address")?;
    Ok(format!("http://{addr}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(root: &Path, manifest_name: &str, manifest: &str) {
        let package = root.join("site");
        fs::create_dir_all(&package).expect("package");
        fs::write(package.join(manifest_name), manifest).expect("manifest");
        fs::write(package.join("index.html"), "<h1>site</h1>").expect("page");
    }

    #[test]
    #[ignore]
    fn debug_phonebook_discovery() {
        let surfaces = discover(&[PathBuf::from("/Users/ajmwagar/.mycelium/spores")]).unwrap();
        for surface in &surfaces {
            eprintln!(
                "surface name={} id={} kind={} entry={}",
                surface.name,
                surface.spore_id,
                surface.kind,
                surface.entry.display()
            );
        }
        assert!(surfaces.iter().any(|surface| surface.name == "phonebook"));
    }

    #[test]
    fn discovers_a_web_surface_from_spore_soil() {
        let temp = tempfile::tempdir().expect("temp");
        package(
            temp.path(),
            "spore.soil",
            r#"(spore
                 (id "org.mycelium.web")
                 (version "0.1.0")
                 (anycast (name "web") (kind "web") (alpns ("soil/http/1")))
                 (surfaces (surface "web" (kind "web") (entry "index.html"))))"#,
        );
        let surfaces = discover(&[temp.path().to_path_buf()]).expect("discover");
        assert_eq!(surfaces.len(), 1);
        let surface = &surfaces[0];
        assert_eq!(surface.spore_id, "org.mycelium.web");
        assert_eq!(surface.version, "0.1.0");
        assert_eq!(surface.name, "web");
        assert_eq!(surface.kind, "web");
        assert_eq!(surface.anycast.alpns, vec!["soil/http/1"]);
        assert_eq!(surface.entry, temp.path().join("site/index.html"));
    }

    #[test]
    fn a_soil_manifest_keeps_its_web_root_and_write_grant() {
        let temp = tempfile::tempdir().expect("temp");
        package(
            temp.path(),
            "spore.soil",
            r#"(spore
                 (id "fpl.fabrication-studio")
                 (version "0.1.0")
                 (anycast (name "studio") (kind "web") (alpns ("soil/http/1")))
                 (surfaces (surface "web" (kind "web") (entry "index.html")))
                 (web (vfs-root "studio"))
                 (grants
                   ("soil:vfs" "read pipeline documents")
                   ("soil:vfs-mut" "save pipeline documents")))"#,
        );
        let surfaces = discover(&[temp.path().to_path_buf()]).expect("discover");
        let surface = &surfaces[0];
        assert_eq!(
            surface.web.as_ref().map(|web| web.vfs_root.as_str()),
            Some("studio")
        );
        assert!(
            surface.writable,
            "the soil:vfs-mut grant must survive discovery"
        );
    }

    #[test]
    fn a_soil_package_without_an_anycast_claim_is_not_leased() {
        let temp = tempfile::tempdir().expect("temp");
        package(
            temp.path(),
            "spore.soil",
            r#"(spore
                 (id "org.mycelium.web")
                 (version "0.1.0")
                 (surfaces (surface "web" (kind "web") (entry "index.html"))))"#,
        );
        assert!(
            discover(&[temp.path().to_path_buf()])
                .expect("discover")
                .is_empty()
        );
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn vfs_children_are_immediate_and_include_empty_directories() {
        let temp = tempfile::tempdir().expect("temp");
        let mut vfs = Vfs::open_with_role(temp.path(), NodeRole::Full).expect("vfs");
        vfs.put(
            "personal/Documents/Invoices/one.pdf",
            b"invoice",
            "application/pdf",
            Expect::Any,
        )
        .expect("nested file");
        vfs.put(
            "personal/Documents/notes.md",
            b"notes",
            "text/markdown",
            Expect::Any,
        )
        .expect("file");
        vfs.put(
            "personal/Projects/hello.txt",
            b"hello",
            "text/plain",
            Expect::Any,
        )
        .expect("file");
        vfs.mkdir("personal/EmptyFolder").expect("empty folder");

        let (children, truncated) = vfs_children(&vfs, "personal", "personal").expect("children");
        assert!(!truncated);
        let names = children
            .iter()
            .map(|child| child["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, ["Documents", "EmptyFolder", "Projects"]);
        assert!(children.iter().all(|child| child["kind"] == "directory"));
        let documents = children
            .iter()
            .find(|child| child["name"] == "Documents")
            .unwrap();
        assert_eq!(documents["items"], 2);
        assert_eq!(documents["size"], 12);
        assert_eq!(documents["relative"], "Documents");

        let (documents, _) =
            vfs_children(&vfs, "personal/Documents", "personal").expect("documents");
        assert_eq!(documents[0]["name"], "Invoices");
        assert_eq!(documents[0]["kind"], "directory");
        assert_eq!(documents[1]["name"], "notes.md");
        assert_eq!(documents[1]["kind"], "file");
        assert_eq!(documents[1]["relative"], "Documents/notes.md");
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn copy_keeps_content_identity_and_never_overwrites() {
        let temp = tempfile::tempdir().expect("temp");
        let mut vfs = Vfs::open_with(temp.path(), NodeRole::Full, Some(&temp.path().join(".cas")))
            .expect("vfs");
        let source = vfs
            .put(
                "personal/notes.md",
                b"same bytes",
                "text/markdown",
                Expect::Any,
            )
            .expect("source");
        let copy =
            vfs_copy(&mut vfs, "personal/notes.md", "personal/copy.md", "fail").expect("copy");
        assert_eq!(copy.content_id, source.content_id);
        assert_eq!(vfs.get("personal/copy.md").unwrap(), b"same bytes");

        let refused = vfs_copy(&mut vfs, "personal/notes.md", "personal/copy.md", "fail")
            .expect_err("an existing target is not overwritten");
        assert!(refused.contains("already exists"), "{refused}");
        assert_eq!(vfs.get("personal/copy.md").unwrap(), b"same bytes");

        let both = vfs_copy(
            &mut vfs,
            "personal/notes.md",
            "personal/copy.md",
            "keep-both",
        )
        .expect("keep both");
        assert_eq!(both.path, "personal/copy (1).md");
        assert_eq!(both.content_id, source.content_id);
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn move_keep_both_renames_without_clobbering() {
        let temp = tempfile::tempdir().expect("temp");
        let mut vfs = Vfs::open_with(temp.path(), NodeRole::Full, Some(&temp.path().join(".cas")))
            .expect("vfs");
        vfs.put("personal/a.txt", b"a", "text/plain", Expect::Any)
            .expect("a");
        vfs.put("personal/b.txt", b"b", "text/plain", Expect::Any)
            .expect("b");
        let moved =
            vfs_move(&mut vfs, "personal/a.txt", "personal/b.txt", "keep-both").expect("move");
        assert_eq!(moved.path, "personal/b (1).txt");
        assert_eq!(vfs.get("personal/b.txt").unwrap(), b"b");
        assert_eq!(vfs.get("personal/b (1).txt").unwrap(), b"a");
        assert!(vfs.file("personal/a.txt").unwrap().is_none());
    }

    #[test]
    fn server_template_renders_with_the_canonical_soil_command() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = tempfile::tempdir().expect("temp");
        let package = temp.path().join("package");
        fs::create_dir_all(package.join("web")).unwrap();
        fs::write(package.join("web/view.soil"), "(defun main () nil)").unwrap();
        let soil_root = temp.path().join("soil");
        fs::create_dir_all(soil_root.join("core")).unwrap();
        fs::create_dir_all(soil_root.join("std/bindings")).unwrap();
        fs::write(soil_root.join("core/prelude.soil"), "").unwrap();
        fs::write(soil_root.join("core/ui.soil"), "").unwrap();
        fs::write(soil_root.join("std/bindings/wasi-cli.soil"), "").unwrap();
        let lang = temp.path().join("soil-lang");
        fs::write(
            &lang,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args\"\nprintf '<!doctype html><h1>ok</h1>'\n",
        )
        .unwrap();
        fs::set_permissions(&lang, fs::Permissions::from_mode(0o755)).unwrap();
        let site = StaticSurface {
            package,
            spore_id: "dev.fungos.arcade.library".into(),
            version: "0.1.0".into(),
            anycast: Anycast {
                name: "arcade".into(),
                kind: "arcade".into(),
                alpns: vec!["soil/http/1".into()],
                ttl_secs: 240,
            },
            entry: temp.path().join("package/web/index.html"),
            name: "arcade".into(),
            kind: "arcade".into(),
            ttl_secs: 240,
            web: Some(Web {
                vfs_root: "arcade".into(),
                template: Some("web/view.soil".into()),
            }),
            writable: false,
            read_records: true,
            read_vfs: true,
            spore_catalog: false,
            image_bridge: false,
        };
        let context = WebContext {
            roots: vec![temp.path().to_path_buf()],
            records: None,
            session_root: None,
            soil_root: Some(soil_root),
            soil_lang: Some(lang),
            arcade_lifecycle: None,
            #[cfg(feature = "wt")]
            arcade_stream: None,
        };
        let html = render_template(&site, "web/view.soil", &context, &json!({"schema":"test"}))
            .expect("template render");
        assert!(html.contains("ok"));
        let args = fs::read_to_string(temp.path().join("args")).unwrap();
        assert!(args.contains("--prelude"), "{args}");
        assert!(args.contains("web/view.soil"), "{args}");
        assert!(args.contains("\"schema\":\"test\""), "{args}");
    }

    #[cfg(feature = "vfs")]
    #[test]
    fn a_web_surface_vfs_root_is_bounded() {
        assert_eq!(
            scoped_path("notes", "hello.md").as_deref(),
            Some("notes/hello.md")
        );
        assert_eq!(
            scoped_path("", "notes/hello.md").as_deref(),
            Some("notes/hello.md")
        );
        assert!(scoped_path("notes", "../secrets").is_none());
    }
}

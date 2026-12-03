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
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

#[cfg(all(feature = "vfs", feature = "principal"))]
use crate::principal_host::{MyceliumCliVerifier, OidcVerifier, Principal, PrincipalKind};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(all(feature = "vfs", feature = "principal"))]
use sha2::{Digest, Sha256};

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
    /// This surface may read the installed-Spore catalog and launch surfaces.
    pub spore_catalog: bool,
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
            let spore_catalog = has_spore_catalog(&manifest.grants);
            if let Some(surface) = static_surface(
                &package,
                manifest.spore.id,
                manifest.spore.version,
                anycast,
                &manifest.surfaces,
                manifest.ui.as_ref(),
                manifest.web,
                writable,
                spore_catalog,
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
    spore_catalog: bool,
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
        web: web.filter(|web| !web.vfs_root.contains("..")),
        writable,
        spore_catalog,
    })
}

/// Host operations a browser surface may call without importing WIT.
///
/// The launcher is HTML/CSS/JS, so it cannot call `soil:spore/catalog` itself.
/// This is the same catalog and launch policy over JSON: one host
/// implementation, two transports.
pub trait SporeApi: Send + Sync {
    fn entries(&self) -> std::result::Result<Value, String>;
    fn launch(&self, id: &str, surface: &str, native: bool) -> std::result::Result<Value, String>;
    fn running(&self) -> std::result::Result<Value, String>;
    fn stop(&self, id: &str) -> std::result::Result<Value, String>;
}

/// Serve one or more static surfaces. The first surface is the fallback when
/// the request Host does not name a package.
///
/// The surface list is shared rather than captured so an install can add a
/// Spore without restarting the listener.
pub fn serve(
    surfaces: Arc<RwLock<Vec<StaticSurface>>>,
    api: Arc<dyn SporeApi>,
    listener: TcpListener,
) -> Result<()> {
    loop {
        let (mut stream, _) = listener.accept()?;
        let sites = sites(&surfaces.read().expect("web surface lock poisoned"));
        let api = Arc::clone(&api);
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
            let _ = handle(stream, &sites, &api);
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

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct FilesAcl {
    owner: String,
    #[serde(default)]
    resource_id: String,
    #[serde(default)]
    admins: BTreeSet<String>,
    #[serde(default)]
    editors: BTreeSet<String>,
    #[serde(default)]
    readers: BTreeSet<String>,
    #[serde(default)]
    invites: Vec<FilesInvite>,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    audit: Vec<FilesAclAudit>,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Clone, Debug, Deserialize, Serialize)]
struct FilesInvite {
    id: String,
    email: String,
    #[serde(default)]
    issuer: String,
    #[serde(default)]
    subject: String,
    role: String,
    token_hash: String,
    created_by: String,
    created_at_ms: i64,
    expires_at_ms: i64,
    #[serde(default)]
    redeemed_at_ms: Option<i64>,
    #[serde(default)]
    revoked_at_ms: Option<i64>,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Clone, Debug, Deserialize, Serialize)]
struct FilesAclAudit {
    schema: String,
    id: String,
    actor: String,
    action: String,
    target: String,
    role: String,
    at_ms: i64,
    acl_revision_before: u64,
    acl_revision_after: u64,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
static FILES_ACL_LOCK: Mutex<()> = Mutex::new(());

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilesAction {
    Read,
    Write,
    Share,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
impl FilesAcl {
    fn effective_role(&self, principal: &Principal) -> &'static str {
        if principal.actor == self.owner {
            "owner"
        } else if self.admins.contains(&principal.actor) {
            "admin"
        } else if self.editors.contains(&principal.actor) {
            "editor"
        } else if self.readers.contains(&principal.actor) {
            "viewer"
        } else {
            "none"
        }
    }

    fn permits(&self, principal: &Principal, action: FilesAction) -> bool {
        match action {
            FilesAction::Share => matches!(self.effective_role(principal), "owner" | "admin"),
            FilesAction::Write => {
                matches!(self.effective_role(principal), "owner" | "admin" | "editor")
            }
            FilesAction::Read => matches!(
                self.effective_role(principal),
                "owner" | "admin" | "editor" | "viewer"
            ),
        }
    }

    fn set_role(&mut self, actor: &str, role: &str) -> std::result::Result<(), String> {
        self.admins.remove(actor);
        self.editors.remove(actor);
        self.readers.remove(actor);
        match role {
            "owner" => {
                self.owner = actor.to_owned();
                Ok(())
            }
            "admin" => {
                if actor == self.owner {
                    return Err("owner role cannot be narrowed to admin".into());
                }
                self.admins.insert(actor.to_owned());
                Ok(())
            }
            "editor" | "writer" => {
                if actor == self.owner {
                    return Err("owner role cannot be narrowed to editor".into());
                }
                self.editors.insert(actor.to_owned());
                Ok(())
            }
            "viewer" | "reader" => {
                if actor == self.owner {
                    return Err("owner role cannot be narrowed to viewer".into());
                }
                self.readers.insert(actor.to_owned());
                Ok(())
            }
            "none" => Ok(()),
            _ => Err("role must be owner, admin, editor/writer, viewer/reader or none".into()),
        }
    }

    fn add_invite(&mut self, invite: FilesInvite) {
        self.invites.push(invite);
    }

    fn find_invite(&self, token_hash: &str) -> Option<&FilesInvite> {
        self.invites
            .iter()
            .find(|invite| invite.token_hash == token_hash)
    }

    fn find_invite_mut(&mut self, token_hash: &str) -> Option<&mut FilesInvite> {
        self.invites
            .iter_mut()
            .find(|invite| invite.token_hash == token_hash)
    }
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_acl_path(desktop_root: &str) -> String {
    format!("{desktop_root}/files-acl.json")
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_acl_path_visible(path: &str, acl_path: &str, is_owner: bool) -> bool {
    is_owner || path != acl_path
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_resource_id(desktop_root: &str) -> String {
    format!("vfs://{}/", desktop_root.trim_matches('/'))
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_invite_token() -> std::result::Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| format!("invite randomness unavailable: {error}"))?;
    Ok(format!(
        "loaminv_{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_principal_matches(invite: &FilesInvite, principal: &Principal) -> bool {
    let email = principal.display_name.as_deref().unwrap_or_default();
    let actor = principal
        .actor
        .strip_prefix("oidc:")
        .unwrap_or(&principal.actor);
    let issuer = actor.split('#').next().unwrap_or_default();
    let subject = actor.split('#').nth(1).unwrap_or_default();
    (invite.email.is_empty() || invite.email.eq_ignore_ascii_case(email))
        && (invite.issuer.is_empty() || invite.issuer == issuer)
        && (invite.subject.is_empty() || invite.subject == subject)
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_oidc_enabled() -> bool {
    std::env::var("LOAM_FILES_OIDC")
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_principal(request: &Request) -> std::result::Result<Principal, (u16, String)> {
    let token = request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or((401, "bearer identity required".to_owned()))?;
    let bin = std::env::var("MYCELIUM_BIN").unwrap_or_else(|_| "mycelium".into());
    let issuer = std::env::var("LOAM_FILES_OIDC_ISSUER").unwrap_or_default();
    let audience = std::env::var("LOAM_FILES_OIDC_AUDIENCE").unwrap_or_default();
    if issuer.is_empty() || audience.is_empty() {
        return Err((503, "OIDC issuer/audience not configured".to_owned()));
    }
    let verifier = MyceliumCliVerifier::new(&bin);
    let verified = verifier
        .verify(token, &issuer, &audience)
        .map_err(|error| (403, format!("identity rejected: {error:?}")))?;
    Ok(Principal {
        actor: verified.principal,
        kind: PrincipalKind::Human,
        display_name: verified.email,
        device: None,
        teams: verified.groups,
        roles: Vec::new(),
        generation: verified.expires_at,
    })
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_action(method: &str, path: &str) -> FilesAction {
    match (method, path) {
        ("POST", "/api/vfs/share" | "/api/vfs/invite" | "/api/vfs/invite/revoke") => {
            FilesAction::Share
        }
        ("POST", "/api/vfs/invite/accept" | "/api/vfs/access") => FilesAction::Read,
        (
            "GET" | "HEAD",
            "/api/vfs/list" | "/api/vfs/read" | "/api/vfs/raw" | "/api/vfs/roots"
            | "/api/vfs/desktops",
        ) => FilesAction::Read,
        _ => FilesAction::Write,
    }
}

#[derive(Deserialize)]
#[cfg(all(feature = "vfs", feature = "principal"))]
struct ShareRequest {
    actor: String,
    role: String,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
impl ShareRequest {
    fn action(&self) -> &'static str {
        if self.role == "none" {
            "revoke"
        } else {
            "share"
        }
    }
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Deserialize)]
struct InviteRequest {
    email: String,
    #[serde(default)]
    issuer: String,
    #[serde(default)]
    subject: String,
    role: String,
    #[serde(default = "files_invite_ttl_seconds")]
    expires_in_seconds: i64,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
fn files_invite_ttl_seconds() -> i64 {
    7 * 24 * 60 * 60
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Deserialize)]
struct InviteAcceptRequest {
    token: String,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[derive(Deserialize)]
struct InviteRevokeRequest {
    id: String,
}

#[cfg(all(feature = "vfs", feature = "principal"))]
#[allow(clippy::too_many_arguments)]
fn files_commit_acl(
    vfs: &mut Vfs,
    desktop_root: &str,
    acl: &mut FilesAcl,
    current_version: u64,
    actor: &str,
    action: &str,
    target: &str,
    role: &str,
) -> std::result::Result<Value, String> {
    let before = acl.revision;
    let after = before.saturating_add(1);
    acl.revision = after;
    let at_ms = now_ms();
    let audit_id = format!("{action}-{at_ms}");
    acl.audit.push(FilesAclAudit {
        schema: "fungos.files.acl.audit.v1".into(),
        id: audit_id.clone(),
        actor: actor.to_owned(),
        action: action.into(),
        target: target.to_owned(),
        role: role.into(),
        at_ms,
        acl_revision_before: before,
        acl_revision_after: after,
    });
    let acl_path = files_acl_path(desktop_root);
    let entry = vfs
        .put(
            &acl_path,
            &serde_json::to_vec_pretty(&acl).map_err(|error| error.to_string())?,
            "application/json",
            Expect::Version(current_version),
        )
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "resource_id": if acl.resource_id.is_empty() { files_resource_id(desktop_root) } else { acl.resource_id.clone() },
        "version": entry.version,
        "revision": acl.revision,
        "audit": audit_id,
        "audit_path": acl_path,
    }))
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
        // One canary process serializes ACL and file operations so a revoke
        // cannot interleave between an authorization check and its write.
        // Multi-process coordination is a separate follow-up.
        let _files_acl_guard = if files_oidc_enabled() {
            match FILES_ACL_LOCK.lock() {
                Ok(guard) => Some(guard),
                Err(_) => {
                    return json_response(
                        stream,
                        503,
                        &json!({"error": "files ACL lock poisoned"}),
                        origin,
                    );
                }
            }
        } else {
            None
        };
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
        let mut files_principal_value: Option<Principal> = None;
        let mut files_acl_value: Option<FilesAcl> = None;
        if files_oidc_enabled() {
            let principal = match files_principal(request) {
                Ok(principal) => principal,
                Err((status, error)) => {
                    return json_response(stream, status, &json!({"error": error}), origin);
                }
            };
            let acl_path = files_acl_path(&desktop_root);
            let acl = match vfs.get(&acl_path) {
                Ok(bytes) => match serde_json::from_slice::<FilesAcl>(&bytes) {
                    Ok(acl) => acl,
                    Err(error) => {
                        return json_response(
                            stream,
                            500,
                            &json!({"error": format!("invalid files ACL: {error}")}),
                            origin,
                        );
                    }
                },
                Err(_) => {
                    return json_response(stream, 403, &json!({"error": "no files ACL"}), origin);
                }
            };
            let action = files_action(method, path);
            let acl_exempt = matches!(path, "/api/vfs/invite/accept" | "/api/vfs/access");
            if !acl_exempt && !acl.permits(&principal, action) {
                return json_response(
                    stream,
                    403,
                    &json!({"error": "principal may not perform this files action"}),
                    origin,
                );
            }
            files_principal_value = Some(principal);
            files_acl_value = Some(acl);
        }
        let files_acl_path_value = files_acl_path(&desktop_root);
        let files_is_owner = files_principal_value
            .as_ref()
            .zip(files_acl_value.as_ref())
            .map(|(principal, acl)| principal.actor == acl.owner)
            .unwrap_or(false);
        let files_acl_protected = files_oidc_enabled();
        let Some(vfs_path) = scoped_path(&desktop_root, &requested) else {
            return json_response(
                stream,
                400,
                &json!({"error": "path escapes the web vfs root"}),
                origin,
            );
        };
        if files_acl_protected && vfs_path == files_acl_path_value {
            if matches!(method, "GET" | "HEAD") {
                if !files_is_owner {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files ACL audit is owner-only"}),
                        origin,
                    );
                }
            } else {
                return json_response(
                    stream,
                    403,
                    &json!({"error": "files ACL is managed by the share endpoint"}),
                    origin,
                );
            }
        }
        match (method, path) {
            ("GET", "/api/vfs/access") => {
                let (Some(principal), Some(acl)) =
                    (files_principal_value.clone(), files_acl_value.clone())
                else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files access requires OIDC and an ACL"}),
                        origin,
                    );
                };
                let role = acl.effective_role(&principal);
                json_response(
                    stream,
                    200,
                    &json!({
                        "resource_id": if acl.resource_id.is_empty() { files_resource_id(&desktop_root) } else { acl.resource_id.clone() },
                        "role": role,
                        "effective": role != "none",
                        "inherited": false,
                        "deny_by_default": true,
                        "owner": acl.owner,
                        "revision": acl.revision,
                        "authenticated": true,
                    }),
                    origin,
                )
            }
            ("POST", "/api/vfs/invite") if site.writable => {
                let (Some(principal), Some(mut acl)) =
                    (files_principal_value.clone(), files_acl_value.clone())
                else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files invites require OIDC and an ACL"}),
                        origin,
                    );
                };
                if !matches!(acl.effective_role(&principal), "owner" | "admin") {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "only the owner or an admin may invite"}),
                        origin,
                    );
                }
                let invite: InviteRequest = match serde_json::from_slice(&request.body) {
                    Ok(invite) => invite,
                    Err(error) => {
                        return json_response(
                            stream,
                            400,
                            &json!({"error": format!("invalid invite body: {error}")}),
                            origin,
                        );
                    }
                };
                let email = invite.email.trim().to_ascii_lowercase();
                if email.is_empty() || !email.contains('@') {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "invite email is required"}),
                        origin,
                    );
                }
                if !matches!(
                    invite.role.as_str(),
                    "viewer" | "reader" | "editor" | "writer" | "admin"
                ) {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "invite role must be viewer, editor or admin"}),
                        origin,
                    );
                }
                let ttl = invite.expires_in_seconds.clamp(60, 30 * 24 * 60 * 60);
                let token = match files_invite_token() {
                    Ok(token) => token,
                    Err(error) => {
                        return json_response(stream, 503, &json!({"error": error}), origin);
                    }
                };
                let at_ms = now_ms();
                let id = format!("invite-{at_ms}-{}", &files_token_hash(&token)[..12]);
                acl.add_invite(FilesInvite {
                    id: id.clone(),
                    email: email.clone(),
                    issuer: invite.issuer.trim().trim_end_matches('/').to_owned(),
                    subject: invite.subject.trim().to_owned(),
                    role: invite.role.clone(),
                    token_hash: files_token_hash(&token),
                    created_by: principal.actor.clone(),
                    created_at_ms: at_ms,
                    expires_at_ms: at_ms + ttl * 1000,
                    redeemed_at_ms: None,
                    revoked_at_ms: None,
                });
                if acl.resource_id.is_empty() {
                    acl.resource_id = files_resource_id(&desktop_root);
                }
                let acl_path = files_acl_path(&desktop_root);
                let Some(current) = vfs.file(&acl_path).ok().flatten() else {
                    return json_response(stream, 403, &json!({"error": "no files ACL"}), origin);
                };
                match files_commit_acl(
                    &mut vfs,
                    &desktop_root,
                    &mut acl,
                    current.version,
                    &principal.actor,
                    "invite",
                    &email,
                    &invite.role,
                ) {
                    Ok(result) => json_response(
                        stream,
                        200,
                        &json!({
                            "invite_id": id,
                            "token": token,
                            "email": email,
                            "role": invite.role,
                            "expires_at_ms": at_ms + ttl * 1000,
                            "resource_id": result["resource_id"],
                            "revision": result["revision"],
                            "audit": result["audit"],
                            "audit_path": result["audit_path"],
                        }),
                        origin,
                    ),
                    Err(error) => json_response(stream, 409, &json!({"error": error}), origin),
                }
            }
            ("POST", "/api/vfs/invite/accept") => {
                let (Some(principal), Some(mut acl)) =
                    (files_principal_value.clone(), files_acl_value.clone())
                else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "invite redemption requires OIDC and an ACL"}),
                        origin,
                    );
                };
                let accept: InviteAcceptRequest = match serde_json::from_slice(&request.body) {
                    Ok(accept) => accept,
                    Err(error) => {
                        return json_response(
                            stream,
                            400,
                            &json!({"error": format!("invalid invite acceptance: {error}")}),
                            origin,
                        );
                    }
                };
                let token_hash = files_token_hash(accept.token.trim());
                let now = now_ms();
                let Some(invite) = acl.find_invite(&token_hash).cloned() else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "invite not found"}),
                        origin,
                    );
                };
                if invite.revoked_at_ms.is_some() {
                    return json_response(stream, 403, &json!({"error": "invite revoked"}), origin);
                }
                if invite.redeemed_at_ms.is_some() {
                    return json_response(
                        stream,
                        409,
                        &json!({"error": "invite already redeemed"}),
                        origin,
                    );
                }
                if invite.expires_at_ms <= now {
                    return json_response(stream, 403, &json!({"error": "invite expired"}), origin);
                }
                if !files_principal_matches(&invite, &principal) {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "invite identity does not match"}),
                        origin,
                    );
                }
                if let Err(error) = acl.set_role(&principal.actor, &invite.role) {
                    return json_response(stream, 400, &json!({"error": error}), origin);
                }
                if let Some(entry) = acl.find_invite_mut(&token_hash) {
                    entry.redeemed_at_ms = Some(now);
                }
                if acl.resource_id.is_empty() {
                    acl.resource_id = files_resource_id(&desktop_root);
                }
                let acl_path = files_acl_path(&desktop_root);
                let Some(current) = vfs.file(&acl_path).ok().flatten() else {
                    return json_response(stream, 403, &json!({"error": "no files ACL"}), origin);
                };
                match files_commit_acl(
                    &mut vfs,
                    &desktop_root,
                    &mut acl,
                    current.version,
                    &principal.actor,
                    "accept",
                    &invite.id,
                    &invite.role,
                ) {
                    Ok(result) => json_response(
                        stream,
                        200,
                        &json!({
                            "accepted": true,
                            "invite_id": invite.id,
                            "role": acl.effective_role(&principal),
                            "resource_id": result["resource_id"],
                            "revision": result["revision"],
                            "audit": result["audit"],
                            "audit_path": result["audit_path"],
                        }),
                        origin,
                    ),
                    Err(error) => json_response(stream, 409, &json!({"error": error}), origin),
                }
            }
            ("POST", "/api/vfs/invite/revoke") if site.writable => {
                let (Some(principal), Some(mut acl)) =
                    (files_principal_value.clone(), files_acl_value.clone())
                else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files invites require OIDC and an ACL"}),
                        origin,
                    );
                };
                if !matches!(acl.effective_role(&principal), "owner" | "admin") {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "only the owner or an admin may revoke invites"}),
                        origin,
                    );
                }
                let revoke: InviteRevokeRequest = match serde_json::from_slice(&request.body) {
                    Ok(revoke) => revoke,
                    Err(error) => {
                        return json_response(
                            stream,
                            400,
                            &json!({"error": format!("invalid invite revoke body: {error}")}),
                            origin,
                        );
                    }
                };
                let Some(invite) = acl
                    .invites
                    .iter()
                    .find(|invite| invite.id == revoke.id)
                    .cloned()
                else {
                    return json_response(
                        stream,
                        404,
                        &json!({"error": "invite not found"}),
                        origin,
                    );
                };
                if invite.redeemed_at_ms.is_some() {
                    return json_response(
                        stream,
                        409,
                        &json!({"error": "invite already redeemed; revoke the membership instead"}),
                        origin,
                    );
                }
                if let Some(entry) = acl.invites.iter_mut().find(|invite| invite.id == revoke.id) {
                    entry.revoked_at_ms = Some(now_ms());
                }
                if acl.resource_id.is_empty() {
                    acl.resource_id = files_resource_id(&desktop_root);
                }
                let acl_path = files_acl_path(&desktop_root);
                let Some(current) = vfs.file(&acl_path).ok().flatten() else {
                    return json_response(stream, 403, &json!({"error": "no files ACL"}), origin);
                };
                match files_commit_acl(
                    &mut vfs,
                    &desktop_root,
                    &mut acl,
                    current.version,
                    &principal.actor,
                    "revoke-invite",
                    &invite.id,
                    &invite.role,
                ) {
                    Ok(result) => json_response(
                        stream,
                        200,
                        &json!({
                            "revoked": invite.id,
                            "resource_id": result["resource_id"],
                            "revision": result["revision"],
                            "audit": result["audit"],
                        }),
                        origin,
                    ),
                    Err(error) => json_response(stream, 409, &json!({"error": error}), origin),
                }
            }
            ("POST", "/api/vfs/share") if site.writable => {
                let (Some(principal), Some(mut acl)) =
                    (files_principal_value.clone(), files_acl_value.clone())
                else {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files sharing requires OIDC and an owner ACL"}),
                        origin,
                    );
                };
                if principal.actor != acl.owner {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "only the owner may share"}),
                        origin,
                    );
                }
                let share: ShareRequest = match serde_json::from_slice(&request.body) {
                    Ok(share) => share,
                    Err(error) => {
                        return json_response(
                            stream,
                            400,
                            &json!({"error": format!("invalid share body: {error}")}),
                            origin,
                        );
                    }
                };
                if share.actor.trim().is_empty() {
                    return json_response(
                        stream,
                        400,
                        &json!({"error": "share actor is required"}),
                        origin,
                    );
                }
                if let Err(error) = acl.set_role(&share.actor, &share.role) {
                    return json_response(stream, 400, &json!({"error": error}), origin);
                }
                let acl_path = files_acl_path(&desktop_root);
                let Some(current) = vfs.file(&acl_path).ok().flatten() else {
                    return json_response(stream, 403, &json!({"error": "no files ACL"}), origin);
                };
                let before = acl.revision;
                let after = before.saturating_add(1);
                acl.revision = after;
                let at_ms = now_ms();
                let audit_id = format!("{}-{at_ms}", share.action());
                acl.audit.push(FilesAclAudit {
                    schema: "fungos.files.acl.audit.v1".into(),
                    id: audit_id.clone(),
                    actor: principal.actor.clone(),
                    action: share.action().into(),
                    target: share.actor.clone(),
                    role: share.role.clone(),
                    at_ms,
                    acl_revision_before: before,
                    acl_revision_after: after,
                });
                match vfs.put(
                    &acl_path,
                    &serde_json::to_vec_pretty(&acl)?,
                    "application/json",
                    Expect::Version(current.version),
                ) {
                    Ok(entry) => json_response(
                        stream,
                        200,
                        &json!({
                            "shared": share.actor,
                            "role": share.role,
                            "version": entry.version,
                            "revision": acl.revision,
                            "audit": audit_id,
                            "audit_path": acl_path,
                        }),
                        origin,
                    ),
                    Err(error) => {
                        json_response(stream, 409, &json!({"error": error.to_string()}), origin)
                    }
                }
            }
            ("GET", "/api/vfs/list") => {
                if !vfs_path.is_empty() && !vfs.is_directory(&vfs_path).unwrap_or(false) {
                    return json_response(
                        stream,
                        404,
                        &json!({"error": "not a directory"}),
                        origin,
                    );
                }
                let (mut entries, truncated) = match vfs_children(&vfs, &vfs_path, &desktop_root) {
                    Ok(children) => children,
                    Err(error) => {
                        return json_response(stream, 500, &json!({"error": error}), origin);
                    }
                };
                if files_acl_protected {
                    entries.retain(|entry| {
                        entry
                            .get("path")
                            .and_then(Value::as_str)
                            .map(|path| {
                                files_acl_path_visible(path, &files_acl_path_value, files_is_owner)
                            })
                            .unwrap_or(true)
                    });
                }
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
                if files_acl_protected && to_path == files_acl_path_value {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files ACL is managed by the share endpoint"}),
                        origin,
                    );
                }
                if files_acl_protected && from_path == files_acl_path_value {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files ACL audit is owner-only"}),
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
                    if files_acl_protected && to_path == files_acl_path_value {
                        results.push(json!({"ok": false, "kind": kind, "from": from, "to": to, "error": "files ACL is managed by the share endpoint"}));
                        continue;
                    }
                    if files_acl_protected && from_path == files_acl_path_value {
                        results.push(json!({"ok": false, "kind": kind, "from": from, "to": to, "error": "files ACL audit is owner-only"}));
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
                if files_acl_protected
                    && (from_path == files_acl_path_value || to_path == files_acl_path_value)
                {
                    return json_response(
                        stream,
                        403,
                        &json!({"error": "files ACL is managed by the share endpoint"}),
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
fn workspace_root() -> PathBuf {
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

fn query_value(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| percent_decode(value))
    })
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

    #[cfg(all(feature = "vfs", feature = "principal"))]
    #[test]
    fn files_acl_path_is_owner_only_for_read_visibility() {
        let acl = "personal/files-acl.json";
        assert!(!files_acl_path_visible(acl, acl, false));
        assert!(files_acl_path_visible(acl, acl, true));
        assert!(files_acl_path_visible("personal/other.txt", acl, false));
    }

    #[cfg(all(feature = "vfs", feature = "principal"))]
    #[test]
    fn files_acl_is_owner_only_for_share_and_denies_by_default() {
        let principal = |actor: &str| Principal {
            actor: actor.into(),
            kind: PrincipalKind::Human,
            display_name: None,
            device: None,
            teams: Vec::new(),
            roles: Vec::new(),
            generation: 1,
        };
        let alice = principal("oidc:sso#alice");
        let bob = principal("oidc:sso#bob");
        let mallory = principal("oidc:sso#mallory");
        let mut acl = FilesAcl {
            owner: alice.actor.clone(),
            ..FilesAcl::default()
        };
        assert!(acl.permits(&alice, FilesAction::Share));
        assert!(!acl.permits(&bob, FilesAction::Read));
        acl.readers.insert(bob.actor.clone());
        assert!(acl.permits(&bob, FilesAction::Read));
        assert!(!acl.permits(&bob, FilesAction::Write));
        assert!(!acl.permits(&bob, FilesAction::Share));
        assert!(!acl.permits(&mallory, FilesAction::Read));
        acl.readers.remove(&bob.actor);
        assert!(!acl.permits(&bob, FilesAction::Read));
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
    #[cfg(all(feature = "vfs", feature = "principal"))]
    #[test]
    #[ignore = "requires LOAM_CANARY_* real FPL Auth OIDC tokens and a disposable VFS root"]
    fn files_acl_real_oidc_invite_accept_revoke_canary() {
        use std::io::{Read as _, Write as _};
        struct Api;
        impl SporeApi for Api {
            fn entries(&self) -> std::result::Result<Value, String> {
                Ok(json!([]))
            }
            fn launch(
                &self,
                _id: &str,
                _surface: &str,
                _native: bool,
            ) -> std::result::Result<Value, String> {
                Ok(json!({}))
            }
            fn running(&self) -> std::result::Result<Value, String> {
                Ok(json!([]))
            }
            fn stop(&self, _id: &str) -> std::result::Result<Value, String> {
                Ok(json!({}))
            }
        }
        let alice_token = std::env::var("LOAM_CANARY_ALICE_TOKEN").expect("alice token");
        let bob_token = std::env::var("LOAM_CANARY_BOB_TOKEN").expect("bob token");
        let alice_principal =
            std::env::var("LOAM_CANARY_ALICE_PRINCIPAL").expect("alice principal");
        let bob_principal = std::env::var("LOAM_CANARY_BOB_PRINCIPAL").expect("bob principal");
        let audience = std::env::var("LOAM_CANARY_AUDIENCE").expect("audience");
        let root = std::env::var("MYCELIUM_VFS_ROOT").expect("vfs root");
        unsafe {
            std::env::set_var("LOAM_FILES_OIDC", "1");
            std::env::set_var("LOAM_FILES_OIDC_ISSUER", "https://sso.fpl.dev");
            std::env::set_var("LOAM_FILES_OIDC_AUDIENCE", audience);
        }
        let root_path = PathBuf::from(&root);
        fs::create_dir_all(root_path.join("personal")).unwrap();
        fs::write(root_path.join("index.html"), "<html>files</html>").unwrap();
        let mut vfs = Vfs::open_with_role(&root_path, NodeRole::Full).unwrap();
        let acl = FilesAcl {
            owner: alice_principal.clone(),
            resource_id: "vfs://canary/".into(),
            revision: 0,
            ..FilesAcl::default()
        };
        vfs.put(
            "personal/files-acl.json",
            serde_json::to_vec_pretty(&acl).unwrap().as_slice(),
            "application/json",
            Expect::Any,
        )
        .unwrap();
        drop(vfs);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let surfaces = Arc::new(RwLock::new(vec![StaticSurface {
            package: root_path.clone(),
            spore_id: "test.files".into(),
            version: "0.1.0".into(),
            anycast: Anycast {
                name: "files".into(),
                kind: "files".into(),
                alpns: vec![],
                ttl_secs: 30,
            },
            entry: root_path.join("index.html"),
            name: "files".into(),
            kind: "web".into(),
            ttl_secs: 30,
            web: Some(Web {
                vfs_root: String::new(),
            }),
            writable: true,
            spore_catalog: false,
        }]));
        std::thread::spawn(move || {
            let _ = serve(surfaces, Arc::new(Api), listener);
        });
        let request = |method: &str, path: &str, token: Option<&str>, body: &str| -> (u16, Value) {
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            let auth = token
                .map(|token| format!("Authorization: Bearer {token}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "{method} {path} HTTP/1.1\r\nHost: files.myc\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{auth}Connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            stream.read_to_string(&mut raw).unwrap();
            let status = raw
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            let payload = raw
                .split_once("\r\n\r\n")
                .map(|(_, body)| body)
                .unwrap_or("");
            (
                status,
                serde_json::from_str(payload).unwrap_or_else(|_| json!({"raw": payload})),
            )
        };
        let list = |token: &str| {
            request(
                "GET",
                "/api/vfs/list?root=vfs&desktop=personal&path=",
                Some(token),
                "",
            )
        };
        let (alice_status, alice_list) = list(&alice_token);
        assert_eq!(alice_status, 200, "{alice_list}");
        assert_eq!(list(&bob_token).0, 403);
        let (status, access) = request(
            "GET",
            "/api/vfs/access?root=vfs&desktop=personal",
            Some(&bob_token),
            "",
        );
        assert_eq!(status, 200);
        assert_eq!(access["role"], "none");
        let invite_body = json!({"email":"bob-canary@example.test","issuer":"https://sso.fpl.dev","role":"viewer","expires_in_seconds":3600}).to_string();
        let (status, invite) = request(
            "POST",
            "/api/vfs/invite?root=vfs&desktop=personal",
            Some(&alice_token),
            &invite_body,
        );
        assert_eq!(status, 200, "{invite}");
        let invite_token = invite["token"].as_str().unwrap().to_owned();
        let invite_id = invite["invite_id"].as_str().unwrap().to_owned();
        let accept_body = json!({"token": invite_token}).to_string();
        let (status, accepted) = request(
            "POST",
            "/api/vfs/invite/accept?root=vfs&desktop=personal",
            Some(&bob_token),
            &accept_body,
        );
        assert_eq!(status, 200, "{accepted}");
        assert_eq!(accepted["role"], "viewer");
        assert_eq!(list(&bob_token).0, 200);
        let (status, denied) = request(
            "POST",
            "/api/vfs/mkdir?root=vfs&desktop=personal&path=bob-write",
            Some(&bob_token),
            "{}",
        );
        assert_eq!(status, 403, "{denied}");
        let (status, replay) = request(
            "POST",
            "/api/vfs/invite/accept?root=vfs&desktop=personal",
            Some(&bob_token),
            &accept_body,
        );
        assert_eq!(status, 409, "{replay}");
        let share_body = json!({"actor": bob_principal, "role":"none"}).to_string();
        let (status, revoked) = request(
            "POST",
            "/api/vfs/share?root=vfs&desktop=personal",
            Some(&alice_token),
            &share_body,
        );
        assert_eq!(status, 200, "{revoked}");
        assert_eq!(list(&bob_token).0, 403);
        let (status, owner_acl) = request(
            "GET",
            "/api/vfs/read?root=vfs&desktop=personal&path=files-acl.json",
            Some(&alice_token),
            "",
        );
        assert_eq!(status, 200);
        let acl_doc: Value = serde_json::from_str(owner_acl["text"].as_str().unwrap()).unwrap();
        assert!(acl_doc["revision"].as_u64().unwrap() >= 3);
        let (status, _reader_acl) = request(
            "GET",
            "/api/vfs/read?root=vfs&desktop=personal&path=files-acl.json",
            Some(&bob_token),
            "",
        );
        assert_eq!(status, 403);
        println!(
            "REAL_OIDC_CANARY_OK invite={invite_id} alice={alice_principal} bob={bob_principal}"
        );
    }
}

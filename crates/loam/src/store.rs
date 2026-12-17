//! Host-owned Spore Store APIs over the existing signed Store index and Loam's
//! atomic install lifecycle.
//!
//! This is not a second registry or scheduler. It reads the same signed index
//! schema the Spore Store already publishes, verifies operator -> delegation ->
//! entry signatures with GnuPG, and delegates every mutation to `install.rs`.
//! The catalog is metadata; package bytes are only installed after the exact
//! catalog digest and publisher signature verify.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::install::{self, InstallOptions};

pub const INVENTORY_SCHEMA: &str = "loam.store.inventory.v1";
pub const CATALOG_SCHEMA: &str = "loam.store.catalog.v1";
pub const UPDATES_SCHEMA: &str = "loam.store.updates.v1";

/// Typed failure for the web/API boundary. Nothing in the Store surface returns
/// a bare string that a client has to guess at.
#[derive(Debug, Clone, Serialize)]
pub struct StoreError {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl StoreError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn detail(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn http_status(&self) -> u16 {
        match self.code.as_str() {
            "permission-approval-required"
            | "already-installed"
            | "update-required"
            | "already-current"
            | "downgrade-refused"
            | "dependency-required"
            | "workload-running" => 409,
            "not-in-catalog"
            | "package-unavailable"
            | "unknown-install"
            | "no-previous-generation" => 404,
            "catalog-unverified" | "unsigned-package" | "signature-invalid" => 403,
            "health-qualification-failed" | "install-failed" | "update-failed" => 424,
            "invalid-request" => 400,
            _ => 500,
        }
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for StoreError {}

/// Where the host looks for the existing signed Store index and its packages.
#[derive(Debug, Clone, Default)]
pub struct StoreOptions {
    pub index: Option<PathBuf>,
    pub packages: Option<PathBuf>,
    pub operator_key: Option<PathBuf>,
    pub media: Option<PathBuf>,
    pub policy: Option<PathBuf>,
    pub node: Option<String>,
    pub device_class: Option<String>,
}

#[cfg(feature = "wasi")]
impl From<crate::config::StoreConfig> for StoreOptions {
    fn from(config: crate::config::StoreConfig) -> Self {
        Self {
            index: config.index,
            packages: config.packages,
            operator_key: config.operator_key,
            media: config.media,
            policy: config.policy,
            node: config.node,
            device_class: config.device_class,
        }
    }
}

// ---- Store index schema (same canonical JSON as soil-store) --------------

const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Index {
    schema: u32,
    source: String,
    checkpoint: Checkpoint,
    #[serde(default)]
    entries: Vec<Entry>,
    #[serde(default)]
    delegations: Vec<Delegation>,
    #[serde(default)]
    revocations: Vec<Revocation>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Checkpoint {
    seq: u64,
    root: String,
    #[serde(default)]
    signature: String,
}

impl Checkpoint {
    fn payload(&self, source: &str) -> String {
        format!(
            "store-checkpoint 1\nsource {source}\nseq {}\nroot {}\n",
            self.seq, self.root
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum EntryKind {
    Add,
    Update,
    Yank,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Update => "update",
            Self::Yank => "yank",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Entry {
    seq: u64,
    kind: EntryKind,
    spore_id: String,
    version: String,
    digest: String,
    package: String,
    #[serde(default)]
    listing: Option<String>,
    #[serde(default)]
    module: Option<String>,
    #[serde(default)]
    ui: Option<String>,
    #[serde(default)]
    grants: Vec<String>,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    devices: Vec<String>,
    #[serde(default)]
    publisher: Option<String>,
    #[serde(default)]
    publisher_key: Option<String>,
    #[serde(default)]
    signature: String,
}

impl Entry {
    fn payload(&self) -> String {
        let mut grants = self.grants.clone();
        grants.sort();
        format!(
            "store-entry 1\nseq {}\nkind {}\nspore {}\nversion {}\ndigest {}\npackage {}\nlisting {}\nmodule {}\nui {}\ngrants {}\nsystem {}\ndevices {}\npublisher {}\npublisher-key {}\n",
            self.seq,
            self.kind.as_str(),
            self.spore_id,
            self.version,
            self.digest,
            self.package,
            self.listing.as_deref().unwrap_or("-"),
            self.module.as_deref().unwrap_or("-"),
            self.ui.as_deref().unwrap_or("-"),
            grants.join(","),
            self.system.as_deref().unwrap_or("-"),
            self.devices.join(","),
            self.publisher.as_deref().unwrap_or("-"),
            self.publisher_key.as_deref().unwrap_or("-"),
        )
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Delegation {
    publisher: String,
    fingerprint: String,
    public_key: String,
    scope: String,
    issued_at: u64,
    expires_at: u64,
    #[serde(default)]
    signature: String,
}

impl Delegation {
    fn payload(&self) -> String {
        format!(
            "store-delegation 1\npublisher {}\nfingerprint {}\nscope {}\nissued-at {}\nexpires-at {}\nkey-sha256 {}\n",
            self.publisher,
            self.fingerprint,
            self.scope,
            self.issued_at,
            self.expires_at,
            hex(&Sha256::digest(self.public_key.as_bytes())),
        )
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct Revocation {
    publisher: String,
    fingerprint: String,
    revoked_at: u64,
    reason: String,
    #[serde(default)]
    signature: String,
}

impl Revocation {
    fn payload(&self) -> String {
        format!(
            "store-revocation 1\npublisher {}\nfingerprint {}\nrevoked-at {}\nreason {}\n",
            self.publisher, self.fingerprint, self.revoked_at, self.reason,
        )
    }
}

#[derive(Debug, Clone)]
struct VerifiedIndex {
    index: Index,
    catalog: BTreeMap<String, Entry>,
    delegations: BTreeMap<(String, String), Delegation>,
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn index_root(entries: &[Entry]) -> String {
    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update(
            format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                entry.seq,
                entry.kind.as_str(),
                entry.spore_id,
                entry.version,
                entry.digest,
                entry.package,
                entry.listing.as_deref().unwrap_or("-"),
                entry.publisher_key.as_deref().unwrap_or("-"),
            )
            .as_bytes(),
        );
    }
    hex(&hasher.finalize())
}

fn fingerprint(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn now_unix_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn verify_index(index: Index, operator_key: &[u8]) -> Result<VerifiedIndex, String> {
    if index.schema != SCHEMA {
        return Err(format!("index schema {} is not {SCHEMA}", index.schema));
    }
    if index.source.trim().is_empty() {
        return Err("index source is empty".into());
    }
    let mut previous = 0;
    for entry in &index.entries {
        if entry.seq <= previous {
            return Err(format!(
                "entry seq {} does not follow {previous}",
                entry.seq
            ));
        }
        previous = entry.seq;
        if entry.spore_id.trim().is_empty() || entry.digest.len() != 64 {
            return Err("entry has invalid identity".into());
        }
        if let Some(key) = &entry.publisher_key
            && !fingerprint(key)
        {
            return Err(format!(
                "{}: publisher key is not a fingerprint",
                entry.spore_id
            ));
        }
    }
    if !index.entries.is_empty() && index.checkpoint.seq < previous {
        return Err("checkpoint does not cover the log".into());
    }
    if index_root(&index.entries) != index.checkpoint.root {
        return Err("checkpoint root does not match the entries".into());
    }
    if !index.checkpoint.signature.trim().is_empty() {
        crate::spore::verify_detached(
            operator_key,
            index.checkpoint.payload(&index.source).as_bytes(),
            index.checkpoint.signature.as_bytes(),
        )
        .map_err(|error| format!("checkpoint signature: {error}"))?;
    }

    let mut revoked = BTreeSet::new();
    for revocation in &index.revocations {
        if !fingerprint(&revocation.fingerprint) || revocation.reason.trim().is_empty() {
            return Err("revocation is invalid".into());
        }
        crate::spore::verify_detached(
            operator_key,
            revocation.payload().as_bytes(),
            revocation.signature.as_bytes(),
        )
        .map_err(|error| format!("{} revocation signature: {error}", revocation.publisher))?;
        revoked.insert((
            revocation.publisher.clone(),
            revocation.fingerprint.to_ascii_uppercase(),
        ));
    }

    let now = now_unix_s();
    let mut delegations = BTreeMap::new();
    for delegation in &index.delegations {
        if !fingerprint(&delegation.fingerprint)
            || delegation.public_key.trim().is_empty()
            || delegation.scope.trim().is_empty()
        {
            return Err("delegation is invalid".into());
        }
        crate::spore::verify_detached(
            operator_key,
            delegation.payload().as_bytes(),
            delegation.signature.as_bytes(),
        )
        .map_err(|error| format!("{} delegation signature: {error}", delegation.publisher))?;
        if delegation.expires_at != 0 && now >= delegation.expires_at {
            return Err(format!("{} delegation is expired", delegation.publisher));
        }
        if !matches!(delegation.scope.as_str(), "spore" | "*") {
            return Err(format!(
                "{} delegation scope {:?} cannot sign Spore entries",
                delegation.publisher, delegation.scope
            ));
        }
        let key = (
            delegation.publisher.clone(),
            delegation.fingerprint.to_ascii_uppercase(),
        );
        if revoked.contains(&key) {
            continue;
        }
        delegations.insert(key, delegation.clone());
    }

    for entry in &index.entries {
        let Some(publisher) = &entry.publisher else {
            return Err(format!("{}: entry has no publisher", entry.spore_id));
        };
        let Some(key) = &entry.publisher_key else {
            return Err(format!("{}: entry names no publisher key", entry.spore_id));
        };
        let key_tuple = (publisher.clone(), key.to_ascii_uppercase());
        if revoked.contains(&key_tuple) {
            continue;
        }
        let delegation = delegations
            .get(&key_tuple)
            .ok_or_else(|| format!("{}: publisher key is not delegated", entry.spore_id))?;
        crate::spore::verify_detached(
            delegation.public_key.as_bytes(),
            entry.payload().as_bytes(),
            entry.signature.as_bytes(),
        )
        .map_err(|error| format!("{} entry signature: {error}", entry.spore_id))?;
    }

    let mut catalog = BTreeMap::new();
    for entry in &index.entries {
        if let (Some(publisher), Some(key)) = (&entry.publisher, &entry.publisher_key)
            && revoked.contains(&(publisher.clone(), key.to_ascii_uppercase()))
        {
            continue;
        }
        match entry.kind {
            EntryKind::Add | EntryKind::Update => {
                catalog.insert(entry.spore_id.clone(), entry.clone());
            }
            EntryKind::Yank => {
                catalog.remove(&entry.spore_id);
            }
        }
    }
    Ok(VerifiedIndex {
        index,
        catalog,
        delegations,
    })
}

fn load_index(options: &StoreOptions) -> Result<VerifiedIndex, StoreError> {
    let Some(path) = &options.index else {
        return Err(StoreError::new(
            "catalog-offline",
            "no Store catalog is configured on this host",
        ));
    };
    let text = fs::read_to_string(path).map_err(|error| {
        StoreError::new(
            "catalog-offline",
            format!("Store catalog {} is not readable: {error}", path.display()),
        )
    })?;
    let index: Index = serde_json::from_str(&text).map_err(|error| {
        StoreError::new(
            "catalog-unverified",
            format!("Store catalog is not valid: {error}"),
        )
    })?;
    let Some(key_path) = &options.operator_key else {
        return Err(StoreError::new(
            "catalog-unverified",
            "Store operator public key is not configured; signed entries cannot be verified",
        ));
    };
    let key = fs::read(key_path).map_err(|error| {
        StoreError::new(
            "catalog-unverified",
            format!(
                "Store operator key {} is not readable: {error}",
                key_path.display()
            ),
        )
    })?;
    verify_index(index, &key).map_err(|reason| StoreError::new("catalog-unverified", reason))
}

// ---- host / inventory helpers -------------------------------------------

pub fn node_id(options: &StoreOptions) -> String {
    if let Some(node) = &options.node {
        return node.clone();
    }
    if let Ok(value) = std::env::var("HOSTNAME")
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    if let Ok(value) = fs::read_to_string("/etc/hostname")
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    if let Ok(value) = std::env::var("COMPUTERNAME")
        && !value.trim().is_empty()
    {
        return value.trim().to_string();
    }
    "local".into()
}

fn platform_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        std::env::consts::OS
    }
}

fn device_class(options: &StoreOptions) -> String {
    options
        .device_class
        .clone()
        .unwrap_or_else(|| "desktop".to_string())
}

fn host_json(options: &StoreOptions) -> Value {
    json!({
        "id": node_id(options),
        "platform": platform_name(),
        "arch": std::env::consts::ARCH,
        "device_class": device_class(options),
    })
}

fn desktops() -> Vec<Value> {
    crate::web::configured_desktops()
}

fn selected_desktop(query: &str) -> String {
    query_value(query, "desktop")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "personal".into())
}

fn target_json(options: &StoreOptions, desktop: &str) -> Value {
    json!({"node": node_id(options), "desktop": desktop})
}

fn source_json(options: &StoreOptions, verified: Option<&VerifiedIndex>) -> Value {
    match verified {
        Some(index) => json!({
            "name": index.index.source,
            "state": "verified",
            "verified": true,
            "available": true,
            "reason": null,
            "checkpoint": index.index.checkpoint.seq,
        }),
        None => {
            let state = if options.index.is_none() {
                "offline"
            } else {
                "unknown"
            };
            json!({
                "name": Value::Null,
                "state": state,
                "verified": false,
                "available": false,
                "reason": null,
                "checkpoint": null,
            })
        }
    }
}

fn disabled_path(root: &Path) -> PathBuf {
    root.join(".loam").join("disabled.json")
}

fn read_disabled(root: &Path) -> BTreeSet<String> {
    fs::read_to_string(disabled_path(root))
        .ok()
        .and_then(|text| serde_json::from_str::<Vec<String>>(&text).ok())
        .map(|values| values.into_iter().collect())
        .unwrap_or_default()
}

pub fn is_disabled(root: &Path, id: &str) -> bool {
    read_disabled(root).contains(id)
}

fn write_disabled(root: &Path, id: &str, disabled: bool) -> Result<(), StoreError> {
    let mut set = read_disabled(root);
    if disabled {
        set.insert(id.to_string());
    } else {
        set.remove(id);
    }
    let path = disabled_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            StoreError::new(
                "state-write-failed",
                format!("create {}: {error}", parent.display()),
            )
        })?;
    }
    let values = set.into_iter().collect::<Vec<_>>();
    let body = serde_json::to_vec_pretty(&values)
        .map_err(|error| StoreError::new("state-write-failed", error.to_string()))?;
    fs::write(&path, body).map_err(|error| {
        StoreError::new(
            "state-write-failed",
            format!("write {}: {error}", path.display()),
        )
    })
}

fn has_signature(package: &Path) -> bool {
    fs::read_dir(package.join(crate::spore::SIGNATURE_DIR))
        .map(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "asc"))
        })
        .unwrap_or(false)
}

fn file_sha256(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(hex(&Sha256::digest(&bytes)))
}

fn ui_digest(package: &Path) -> Option<String> {
    let root = package.join("ui");
    if !root.is_dir() {
        return None;
    }
    let mut lines = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "lua")
                && let Some(hash) = file_sha256(&path)
            {
                let rel = path.strip_prefix(package).unwrap_or(&path);
                lines.push(format!("{hash} {}", rel.display()));
            }
        }
    }
    lines.sort();
    if lines.is_empty() {
        None
    } else {
        Some(hex(&Sha256::digest(lines.join("\n").as_bytes())))
    }
}

fn manifest_surface_names(manifest: &crate::spore::Manifest) -> Vec<String> {
    manifest
        .surfaces
        .iter()
        .map(|surface| surface.name.clone())
        .collect()
}

struct InstalledRow {
    value: Value,
    grants: BTreeSet<String>,
    module: Option<String>,
    ui: Option<String>,
    system: Option<String>,
    root: PathBuf,
}

fn managed_rows(roots: &[PathBuf], options: &StoreOptions) -> Vec<InstalledRow> {
    let mut rows = Vec::new();
    let registry = crate::command::CommandRegistry::scan_roots(roots).ok();
    let _ = options;
    for root in roots {
        let disabled = read_disabled(root);
        let status = match install::status(root) {
            Ok(status) => status,
            Err(_) => continue,
        };
        for record in status.installs {
            let package_dir = root.join(&record.package);
            let manifest = if record.package.ends_with(".wasm") {
                None
            } else {
                crate::spore::load_source(&package_dir).ok()
            };
            let kind = if manifest.is_some() {
                "spore"
            } else {
                "command"
            };
            let grants = manifest
                .as_ref()
                .map(|m| m.grants.keys().cloned().collect::<BTreeSet<_>>())
                .unwrap_or_default();
            let grants_map = manifest
                .as_ref()
                .map(|m| m.grants.clone())
                .unwrap_or_default();
            let commands = registry
                .as_ref()
                .map(|reg| {
                    reg.entries()
                        .filter(|entry| entry.package == package_dir || entry.package == root.join(&record.package))
                        .map(|entry| json!({"name": entry.name, "version": entry.version, "summary": entry.summary, "requires": entry.requires}))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let surfaces = manifest
                .as_ref()
                .map(|m| {
                    m.surfaces
                        .iter()
                        .map(|s| json!({"name": s.name, "kind": s.kind.as_str()}))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let is_disabled = disabled.contains(&record.id);
            let doctor = install::doctor(root, Some(&record.id), None).ok();
            let issues = doctor
                .as_ref()
                .map(|report| {
                    report
                        .issues
                        .iter()
                        .map(|issue| json!({"kind": issue.kind, "detail": issue.detail}))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let health = if issues.is_empty() && record.drift.is_none() {
                "ok"
            } else {
                "degraded"
            };
            let state = if is_disabled {
                "disabled"
            } else if record.drift.is_some() {
                "drifted"
            } else if health == "ok" {
                "healthy"
            } else {
                "degraded"
            };
            let signature = if record.dev {
                json!({"status": "unsigned-dev", "present": has_signature(&package_dir)})
            } else if has_signature(&package_dir) {
                json!({"status": "verified-at-install", "present": true})
            } else {
                json!({"status": "unknown", "present": false})
            };
            let module = manifest
                .as_ref()
                .and_then(|m| m.module.as_ref())
                .and_then(|module| file_sha256(&package_dir.join(&module.path)));
            let ui = ui_digest(&package_dir);
            let role = if kind == "command" || !commands.is_empty() {
                "command"
            } else if !surfaces.is_empty()
                || manifest
                    .as_ref()
                    .is_some_and(|m| !m.launch.surfaces.is_empty())
            {
                "app"
            } else {
                "package"
            };
            let desktop_scope = manifest
                .as_ref()
                .and_then(|m| m.web.as_ref())
                .map(|web| web.vfs_root.clone())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "node".to_string());
            let default_surface = manifest.as_ref().map(|m| m.launch.default.clone());
            let row = json!({
                "id": record.id,
                "name": manifest.as_ref().map(|m| m.spore.name.clone()).unwrap_or_else(|| record.id.clone()),
                "title": manifest.as_ref().and_then(|m| m.spore.title.clone()).unwrap_or_else(|| manifest.as_ref().map(|m| m.spore.name.clone()).unwrap_or_else(|| record.id.clone())),
                "version": record.version,
                "digest": record.package_digest,
                "kind": kind,
                "role": role,
                "managed": true,
                "root": root,
                "package": record.package,
                "generation": record.current,
                "previous": record.previous,
                "state": state,
                "disabled": is_disabled,
                "running": false,
                "health": {"status": health, "issues": issues, "drift": record.drift},
                "signature": signature,
                "grants": grants_map,
                "permissions": grants,
                "commands": commands,
                "surfaces": surfaces,
                "default_surface": default_surface,
                "license": manifest.as_ref().map(|m| m.spore.license.clone()),
                "summary": manifest.as_ref().map(|m| m.spore.summary.clone()),
                "description": manifest.as_ref().and_then(|m| m.spore.description.clone()),
                "desktop": desktop_scope,
                "module_digest": module,
                "ui_digest": ui,
            });
            rows.push(InstalledRow {
                value: row,
                grants,
                module,
                ui,
                system: manifest
                    .as_ref()
                    .and_then(|m| m.system.as_ref().map(|s| s.role.clone())),
                root: root.clone(),
            });
        }
    }
    rows
}

fn add_unmanaged_rows(roots: &[PathBuf], rows: &mut Vec<InstalledRow>) {
    let known: BTreeSet<(PathBuf, String)> = rows
        .iter()
        .map(|row| {
            (
                row.root.clone(),
                row.value["id"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let package_dir = entry.path();
            if !package_dir.is_dir() {
                continue;
            }
            let is_spore = package_dir.join("spore.toml").is_file()
                || package_dir.join("spore.soil").is_file();
            let is_command = package_dir.join("command.toml").is_file();
            if !is_spore && !is_command {
                continue;
            }
            let manifest = if is_spore {
                crate::spore::load_source(&package_dir).ok()
            } else {
                None
            };
            let id = manifest.as_ref().map(|m| m.spore.id.clone()).or_else(|| {
                crate::command::package_commands(&package_dir)
                    .ok()
                    .and_then(|entries| entries.first().map(|e| e.name.clone()))
            });
            let Some(id) = id else { continue };
            if known.contains(&(root.clone(), id.clone())) {
                continue;
            }
            let lock = if is_spore {
                crate::spore::check(&package_dir).ok()
            } else {
                None
            };
            let version = manifest
                .as_ref()
                .map(|m| m.spore.version.clone())
                .or_else(|| {
                    crate::command::package_commands(&package_dir)
                        .ok()
                        .and_then(|entries| entries.first().map(|e| e.version.clone()))
                })
                .unwrap_or_else(|| "unknown".into());
            let grants = manifest
                .as_ref()
                .map(|m| m.grants.keys().cloned().collect::<BTreeSet<_>>())
                .unwrap_or_default();
            let grants_map = manifest
                .as_ref()
                .map(|m| m.grants.clone())
                .unwrap_or_default();
            let row = json!({
                "id": id,
                "name": manifest.as_ref().map(|m| m.spore.name.clone()).unwrap_or_else(|| id.clone()),
                "title": manifest.as_ref().and_then(|m| m.spore.title.clone()).unwrap_or_else(|| id.clone()),
                "version": version,
                "digest": lock.as_ref().map(|l| l.digest.clone()),
                "kind": if is_spore { "spore" } else { "command" },
                "role": if is_spore { "package" } else { "command" },
                "managed": false,
                "root": root,
                "package": package_dir.file_name().and_then(|v| v.to_str()).unwrap_or("").to_string(),
                "generation": null,
                "previous": null,
                "state": "unmanaged",
                "disabled": read_disabled(root).contains(&id),
                "running": false,
                "health": {"status": "unknown", "issues": [], "drift": null},
                "signature": {"status": if has_signature(&package_dir) { "present-unverified" } else { "missing" }, "present": has_signature(&package_dir)},
                "grants": grants_map,
                "permissions": grants,
                "commands": [],
                "surfaces": manifest.as_ref().map(manifest_surface_names).unwrap_or_default(),
                "default_surface": manifest.as_ref().map(|m| m.launch.default.clone()),
                "license": manifest.as_ref().map(|m| m.spore.license.clone()),
                "summary": manifest.as_ref().map(|m| m.spore.summary.clone()),
                "description": manifest.as_ref().and_then(|m| m.spore.description.clone()),
                "desktop": "node",
                "module_digest": null,
                "ui_digest": null,
            });
            rows.push(InstalledRow {
                value: row,
                grants,
                module: None,
                ui: None,
                system: manifest
                    .as_ref()
                    .and_then(|m| m.system.as_ref().map(|s| s.role.clone())),
                root: root.clone(),
            });
        }
    }
}

fn apply_running(rows: &mut [InstalledRow], running: &BTreeSet<String>) {
    for row in rows {
        if let Some(id) = row.value["id"].as_str()
            && running.contains(id)
            && let Some(obj) = row.value.as_object_mut()
        {
            obj.insert("running".into(), Value::Bool(true));
        }
    }
}

fn command_inventory(roots: &[PathBuf]) -> Vec<Value> {
    match crate::command::CommandRegistry::scan_roots(roots) {
        Ok(registry) => registry
            .entries()
            .map(|entry| {
                json!({
                    "name": entry.name,
                    "version": entry.version,
                    "summary": entry.summary,
                    "package": entry.package,
                    "requires": entry.requires,
                    "warm": entry.runtime_module.is_some(),
                })
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub fn inventory(
    roots: &[PathBuf],
    options: &StoreOptions,
    query: &str,
    running: &BTreeSet<String>,
) -> Result<Value, StoreError> {
    let desktop = selected_desktop(query);
    let mut rows = managed_rows(roots, options);
    let installed_ids = rows
        .iter()
        .map(|row| row.value["id"].as_str().unwrap_or_default().to_string())
        .collect::<BTreeSet<_>>();
    add_unmanaged_rows(roots, &mut rows);
    apply_running(&mut rows, running);
    let mut installed = rows.into_iter().map(|row| row.value).collect::<Vec<_>>();
    installed.sort_by_key(|row| {
        row["title"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
    });
    let apps = installed
        .iter()
        .filter(|row| row["role"] == "app")
        .cloned()
        .collect::<Vec<_>>();
    Ok(json!({
        "schema": INVENTORY_SCHEMA,
        "ok": true,
        "node": host_json(options),
        "desktop": desktop,
        "desktops": desktops(),
        "target": target_json(options, &selected_desktop(query)),
        "observed_at_ms": now_ms(),
        "roots": roots,
        "installed": installed,
        "apps": apps,
        "commands": command_inventory(roots),
        "installed_count": installed_ids.len(),
    }))
}

fn catalog_source(options: &StoreOptions) -> (Option<VerifiedIndex>, Value) {
    match load_index(options) {
        Ok(index) => {
            let source = source_json(options, Some(&index));
            (Some(index), source)
        }
        Err(error) => {
            let state = if error.code == "catalog-offline" {
                "offline"
            } else {
                "unverified"
            };
            let source = json!({
                "name": Value::Null,
                "state": state,
                "verified": false,
                "available": false,
                "reason": error.message,
                "checkpoint": null,
            });
            (None, source)
        }
    }
}

struct PackageFacts {
    summary: String,
    description: Option<String>,
    name: Option<String>,
    title: Option<String>,
    categories: Vec<String>,
    devices: Vec<String>,
    hardware: Vec<String>,
    grants: Vec<String>,
    license: Option<String>,
    engine_target: Option<String>,
    default_surface: Option<String>,
    surfaces: Vec<String>,
    module_digest: Option<String>,
    ui_digest: Option<String>,
}

fn package_facts(options: &StoreOptions, digest: &str) -> Option<PackageFacts> {
    let packages = options.packages.as_ref()?;
    let bytes = fs::read(packages.join(format!("{digest}.spore"))).ok()?;
    let (manifest, _lock, _files) = crate::spore::read_package(&bytes).ok()?;
    let package_dir = packages.join(format!("{digest}.unpacked"));
    let _ = package_dir;
    let ui = None;
    Some(PackageFacts {
        summary: manifest.spore.summary.clone(),
        description: manifest.spore.description.clone(),
        name: Some(manifest.spore.name.clone()),
        title: manifest.spore.title.clone(),
        categories: manifest
            .catalog
            .as_ref()
            .map(|catalog| catalog.categories.clone())
            .unwrap_or_default(),
        devices: manifest
            .placement
            .as_ref()
            .map(|placement| placement.devices.clone())
            .unwrap_or_default(),
        hardware: manifest
            .placement
            .as_ref()
            .map(|placement| placement.requires.clone())
            .unwrap_or_default(),
        grants: manifest.grants.keys().cloned().collect(),
        license: Some(manifest.spore.license.clone()),
        engine_target: Some(manifest.engine.target.clone()),
        default_surface: Some(manifest.launch.default.clone()),
        surfaces: manifest
            .surfaces
            .iter()
            .map(|surface| surface.name.clone())
            .collect(),
        module_digest: manifest.module.as_ref().and_then(|module| {
            let bytes = fs::read(packages.join(format!("{digest}.spore"))).ok()?;
            let (_, _, files) = crate::spore::read_package(&bytes).ok()?;
            files
                .get(&module.path)
                .map(|data| hex(&Sha256::digest(data)))
        }),
        ui_digest: ui,
    })
}

fn package_available(options: &StoreOptions, digest: &str) -> bool {
    options
        .packages
        .as_ref()
        .map(|dir| dir.join(format!("{digest}.spore")).is_file())
        .unwrap_or(false)
}

fn catalog_row(
    options: &StoreOptions,
    entry: &Entry,
    installed: Option<&InstalledRow>,
    host_device: &str,
    desktop: &str,
) -> Value {
    let facts = package_facts(options, &entry.digest);
    let grants = if entry.grants.is_empty() {
        facts
            .as_ref()
            .map(|facts| facts.grants.clone())
            .unwrap_or_default()
    } else {
        entry.grants.clone()
    };
    let devices = if entry.devices.is_empty() {
        facts
            .as_ref()
            .map(|facts| facts.devices.clone())
            .unwrap_or_default()
    } else {
        entry.devices.clone()
    };
    let compatible = devices.is_empty() || devices.iter().any(|device| device == host_device);
    let state = match installed {
        None => "available",
        Some(row) if row.value["digest"].as_str() == Some(entry.digest.as_str()) => "installed",
        Some(_) => "update",
    };
    let installed_version =
        installed.and_then(|row| row.value["version"].as_str().map(str::to_string));
    let available = package_available(options, &entry.digest);
    let summary = facts
        .as_ref()
        .map(|facts| facts.summary.clone())
        .unwrap_or_default();
    let description = facts
        .as_ref()
        .and_then(|facts| facts.description.clone())
        .or_else(|| Some(summary.clone()));
    let name = facts
        .as_ref()
        .and_then(|facts| facts.name.clone())
        .unwrap_or_else(|| {
            entry
                .spore_id
                .rsplit('.')
                .next()
                .unwrap_or(&entry.spore_id)
                .to_string()
        });
    let title = facts
        .as_ref()
        .and_then(|facts| facts.title.clone())
        .unwrap_or_else(|| name.clone());
    json!({
        "id": entry.spore_id,
        "name": name,
        "title": title,
        "version": entry.version,
        "digest": entry.digest,
        "package": entry.package,
        "publisher": entry.publisher,
        "publisher_key": entry.publisher_key,
        "verified": true,
        "state": state,
        "installed_version": installed_version,
        "installed_digest": installed.map(|row| row.value["digest"].clone()),
        "summary": summary,
        "description": description,
        "categories": facts.as_ref().map(|facts| facts.categories.clone()).unwrap_or_default(),
        "keywords": [],
        "requirements": {
            "devices": devices,
            "hardware": facts.as_ref().map(|facts| facts.hardware.clone()).unwrap_or_default(),
        },
        "compatible": compatible,
        "incompatible_reason": if compatible { Value::Null } else { json!(format!("requires one of: {}", devices.join(", "))) },
        "platform": {
            "engine_target": facts.as_ref().and_then(|facts| facts.engine_target.clone()),
        },
        "grants": grants,
        "permissions": grants,
        "license": facts.as_ref().and_then(|facts| facts.license.clone()),
        "default_surface": facts.as_ref().and_then(|facts| facts.default_surface.clone()),
        "surfaces": facts.as_ref().map(|facts| facts.surfaces.clone()).unwrap_or_default(),
        "module_digest": facts.as_ref().and_then(|facts| facts.module_digest.clone()),
        "ui_digest": facts.as_ref().and_then(|facts| facts.ui_digest.clone()),
        "system": entry.system,
        "install_target": target_json(options, desktop),
        "package_available": available,
        "action": if state == "installed" { "none" } else if state == "update" { "update" } else { "install" },
    })
}

fn installed_map(rows: &[InstalledRow]) -> BTreeMap<String, &InstalledRow> {
    rows.iter()
        .filter_map(|row| row.value["id"].as_str().map(|id| (id.to_string(), row)))
        .collect()
}

fn decode_query(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                if let Some(byte) = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn query_value(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if decode_query(name) == key {
            return Some(decode_query(value));
        }
    }
    None
}

pub fn catalog(
    roots: &[PathBuf],
    options: &StoreOptions,
    query: &str,
) -> Result<Value, StoreError> {
    let desktop = selected_desktop(query);
    let host = device_class(options);
    let (verified, source) = catalog_source(options);
    let mut rows = managed_rows(roots, options);
    add_unmanaged_rows(roots, &mut rows);
    let installed = installed_map(&rows);
    let search = query_value(query, "q").unwrap_or_default().to_lowercase();
    let category = query_value(query, "category").unwrap_or_default();
    let mut entries = Vec::new();
    let mut categories = BTreeSet::new();
    if let Some(verified) = &verified {
        for entry in verified.catalog.values() {
            let row = catalog_row(
                options,
                entry,
                installed.get(&entry.spore_id).copied(),
                &host,
                &desktop,
            );
            for cat in row["categories"].as_array().cloned().unwrap_or_default() {
                if let Some(cat) = cat.as_str() {
                    categories.insert(cat.to_string());
                }
            }
            if !category.is_empty()
                && !row["categories"]
                    .as_array()
                    .map(|cats| {
                        cats.iter()
                            .any(|cat| cat.as_str() == Some(category.as_str()))
                    })
                    .unwrap_or(false)
            {
                continue;
            }
            if !search.is_empty() {
                let haystack = format!(
                    "{} {} {} {} {}",
                    row["id"].as_str().unwrap_or_default(),
                    row["name"].as_str().unwrap_or_default(),
                    row["title"].as_str().unwrap_or_default(),
                    row["summary"].as_str().unwrap_or_default(),
                    row["description"].as_str().unwrap_or_default(),
                )
                .to_lowercase();
                if !search
                    .split_whitespace()
                    .all(|word| haystack.contains(word))
                {
                    continue;
                }
            }
            entries.push(row);
        }
    }
    entries.sort_by(|left, right| {
        left["title"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .cmp(
                &right["title"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
            )
    });
    Ok(json!({
        "schema": CATALOG_SCHEMA,
        "ok": true,
        "source": source,
        "node": host_json(options),
        "desktop": desktop,
        "desktops": desktops(),
        "target": target_json(options, &desktop),
        "categories": categories.into_iter().collect::<Vec<_>>(),
        "entries": entries,
    }))
}

fn classify_update(installed: &InstalledRow, entry: &Entry) -> (String, String) {
    let entry_grants: BTreeSet<String> = entry.grants.iter().cloned().collect();
    let added = entry_grants
        .difference(&installed.grants)
        .cloned()
        .collect::<Vec<_>>();
    if !added.is_empty() {
        return ("consent".into(), format!("asks for {}", added.join(", ")));
    }
    let installed_system = installed.system.as_deref();
    if installed_system != entry.system.as_deref() {
        return (
            "system".into(),
            "system role or publisher changed; needs explicit approval".into(),
        );
    }
    let module_same = installed.module.is_some() && installed.module == entry.module;
    let ui_changed = installed.ui.is_some() && installed.ui != entry.ui;
    if module_same && ui_changed {
        return (
            "live".into(),
            "view-only change; applies without restart".into(),
        );
    }
    (
        "restart".into(),
        "module or assets changed; applies at next launch".into(),
    )
}

fn read_policy(options: &StoreOptions) -> BTreeMap<String, String> {
    options
        .policy
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<BTreeMap<String, String>>(&text).ok())
        .unwrap_or_default()
}

pub fn set_policy(options: &StoreOptions, id: &str, mode: &str) -> Result<Value, StoreError> {
    if !matches!(mode, "manual" | "automatic") {
        return Err(StoreError::new(
            "invalid-request",
            "policy mode must be manual or automatic",
        ));
    }
    let Some(path) = &options.policy else {
        return Err(StoreError::new(
            "state-write-failed",
            "no Store policy path is configured on this host",
        ));
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            StoreError::new(
                "state-write-failed",
                format!("create {}: {error}", parent.display()),
            )
        })?;
    }
    let mut policy = read_policy(options);
    policy.insert(id.to_string(), mode.to_string());
    let body = serde_json::to_vec_pretty(&policy)
        .map_err(|error| StoreError::new("state-write-failed", error.to_string()))?;
    fs::write(path, body).map_err(|error| {
        StoreError::new(
            "state-write-failed",
            format!("write {}: {error}", path.display()),
        )
    })?;
    Ok(json!({"ok": true, "id": id, "policy": mode}))
}

pub fn updates(
    roots: &[PathBuf],
    options: &StoreOptions,
    query: &str,
) -> Result<Value, StoreError> {
    let desktop = selected_desktop(query);
    let (verified, source) = catalog_source(options);
    let mut rows = managed_rows(roots, options);
    add_unmanaged_rows(roots, &mut rows);
    let policy = read_policy(options);
    let mut updates = Vec::new();
    let mut current = Vec::new();
    let mut yanked = Vec::new();
    let mut rollback = Vec::new();
    if let Some(verified) = &verified {
        for row in &rows {
            let Some(id) = row.value["id"].as_str() else {
                continue;
            };
            if let Some(previous) = row.value["previous"].as_str() {
                rollback.push(json!({
                    "id": id,
                    "current_version": row.value["version"],
                    "current_digest": row.value["digest"],
                    "previous_generation": previous,
                }));
            }
            let Some(entry) = verified.catalog.get(id) else {
                yanked.push(json!({"id": id, "reason": "no longer listed by the active source"}));
                continue;
            };
            if row.value["digest"].as_str() == Some(entry.digest.as_str()) {
                current.push(id.to_string());
                continue;
            }
            let installed_version = row.value["version"].as_str().unwrap_or("0");
            let (class, reason) =
                if crate::install::version_compare(&entry.version, installed_version)
                    .is_some_and(|order| order.is_lt())
                {
                    (
                        "hold".into(),
                        format!("source offers older version than installed {installed_version}"),
                    )
                } else {
                    classify_update(row, entry)
                };
            let mode = policy.get(id).cloned().unwrap_or_else(|| "manual".into());
            let have: BTreeSet<String> = row.grants.clone();
            let want: BTreeSet<String> = entry.grants.iter().cloned().collect();
            let grants_added = want.difference(&have).cloned().collect::<Vec<_>>();
            updates.push(json!({
                "id": id,
                "name": row.value["title"],
                "from": installed_version,
                "to": entry.version,
                "digest": entry.digest,
                "class": class,
                "reason": reason,
                "policy": mode,
                "automatic": mode == "automatic" && matches!(class.as_str(), "live" | "restart"),
                "progress": if row.value["running"] == true { "waiting-for-idle" } else { "ready" },
                "health": row.value["health"],
                "grants_added": grants_added,
            }));
        }
    }
    updates.sort_by(|left, right| left["id"].as_str().cmp(&right["id"].as_str()));
    Ok(json!({
        "schema": UPDATES_SCHEMA,
        "ok": true,
        "source": source,
        "node": host_json(options),
        "desktop": desktop,
        "target": target_json(options, &desktop),
        "updates": updates,
        "current": current,
        "yanked": yanked,
        "rollback_available": rollback,
    }))
}

// ---- actions -------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ActionRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    approve_permissions: bool,
    #[serde(default)]
    desktop: Option<String>,
    #[serde(default)]
    mode: Option<String>,
}

fn parse_action(body: &[u8]) -> Result<ActionRequest, StoreError> {
    if body.is_empty() {
        return Ok(ActionRequest::default());
    }
    serde_json::from_slice(body).map_err(|error| {
        StoreError::new("invalid-request", format!("invalid JSON request: {error}"))
    })
}

fn spores_root(roots: &[PathBuf]) -> PathBuf {
    roots
        .get(1)
        .or_else(|| roots.first())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("spores"))
}

fn find_installed(roots: &[PathBuf], id: &str) -> Option<(PathBuf, install::InstallRecord)> {
    for root in roots {
        if let Ok(status) = install::status(root)
            && let Some(record) = status.installs.into_iter().find(|record| record.id == id)
        {
            return Some((root.clone(), record));
        }
    }
    None
}

fn verified_entry(
    options: &StoreOptions,
    id: &str,
    digest: &str,
) -> Result<(VerifiedIndex, Entry, Delegation), StoreError> {
    let verified = load_index(options)?;
    let entry = verified.catalog.get(id).cloned().ok_or_else(|| {
        StoreError::new(
            "not-in-catalog",
            format!("{id} is not in the verified catalog"),
        )
    })?;
    if entry.digest != digest {
        return Err(StoreError::new(
            "not-in-catalog",
            format!("{id} {digest} is not the exact verified catalog digest"),
        ));
    }
    let Some(publisher) = entry.publisher.clone() else {
        return Err(StoreError::new(
            "catalog-unverified",
            "entry has no publisher",
        ));
    };
    let Some(key) = entry.publisher_key.clone() else {
        return Err(StoreError::new(
            "catalog-unverified",
            "entry has no publisher key",
        ));
    };
    let delegation = verified
        .delegations
        .get(&(publisher, key.to_ascii_uppercase()))
        .cloned()
        .ok_or_else(|| StoreError::new("catalog-unverified", "publisher key is not delegated"))?;
    Ok((verified, entry, delegation))
}

fn stage_verified_package(
    options: &StoreOptions,
    entry: &Entry,
    delegation: &Delegation,
    root: &Path,
) -> Result<(tempfile::TempDir, PathBuf, Vec<u8>, Vec<u8>), StoreError> {
    let Some(packages) = &options.packages else {
        return Err(StoreError::new(
            "package-unavailable",
            "no Store package directory is configured on this host",
        ));
    };
    let tar_path = packages.join(format!("{}.spore", entry.digest));
    let sig_path = packages.join(format!("{}.spore.asc", entry.digest));
    let bytes = fs::read(&tar_path).map_err(|error| {
        StoreError::new(
            "package-unavailable",
            format!("package {} is unavailable: {error}", tar_path.display()),
        )
    })?;
    let signature = fs::read(&sig_path).map_err(|error| {
        StoreError::new(
            "unsigned-package",
            format!(
                "package signature {} is unavailable: {error}",
                sig_path.display()
            ),
        )
    })?;
    crate::spore::verify_detached(delegation.public_key.as_bytes(), &bytes, &signature).map_err(
        |error| StoreError::new("signature-invalid", format!("package signature: {error}")),
    )?;
    let (manifest, lock) = crate::spore::verify(&bytes)
        .map_err(|error| StoreError::new("signature-invalid", format!("package lock: {error}")))?;
    if lock.digest != entry.digest
        || manifest.spore.id != entry.spore_id
        || manifest.spore.version != entry.version
    {
        return Err(StoreError::new(
            "signature-invalid",
            "package identity does not match the verified catalog entry",
        ));
    }
    let stage_parent = root.join(".loam");
    fs::create_dir_all(&stage_parent).map_err(|error| {
        StoreError::new(
            "install-failed",
            format!("create staging parent {}: {error}", stage_parent.display()),
        )
    })?;
    let temp = tempfile::tempdir_in(&stage_parent).map_err(|error| {
        StoreError::new("install-failed", format!("create staging dir: {error}"))
    })?;
    let package = temp.path().join("pkg");
    fs::create_dir_all(&package).map_err(|error| {
        StoreError::new("install-failed", format!("create staging package: {error}"))
    })?;
    crate::spore::unpack(&bytes, &package)
        .map_err(|error| StoreError::new("install-failed", format!("unpack package: {error}")))?;
    fs::write(package.join(crate::spore::LOCK_NAME), lock.render())
        .map_err(|error| StoreError::new("install-failed", format!("write lock: {error}")))?;
    let sig_dir = package.join(crate::spore::SIGNATURE_DIR);
    fs::create_dir_all(&sig_dir).map_err(|error| {
        StoreError::new("install-failed", format!("create signatures: {error}"))
    })?;
    fs::write(
        sig_dir.join(format!("{}.asc", delegation.fingerprint)),
        &signature,
    )
    .map_err(|error| StoreError::new("install-failed", format!("write signature: {error}")))?;
    Ok((
        temp,
        package,
        delegation.public_key.as_bytes().to_vec(),
        bytes,
    ))
}

fn permission_check(
    installed: Option<&InstalledRow>,
    entry: &Entry,
    approve: bool,
    action: &str,
) -> Result<(), StoreError> {
    let have: BTreeSet<String> = installed.map(|row| row.grants.clone()).unwrap_or_default();
    let want: BTreeSet<String> = entry.grants.iter().cloned().collect();
    let added = want.difference(&have).cloned().collect::<Vec<_>>();
    let removed = have.difference(&want).cloned().collect::<Vec<_>>();
    if !added.is_empty() && !approve {
        return Err(StoreError::new(
            "permission-approval-required",
            format!(
                "{action} {} requires approval for {} new permission(s)",
                entry.spore_id,
                added.len()
            ),
        )
        .detail(json!({
            "id": entry.spore_id,
            "digest": entry.digest,
            "added": added,
            "removed": removed,
            "action": action,
        })));
    }
    Ok(())
}

pub fn action(
    roots: &[PathBuf],
    options: &StoreOptions,
    action: &str,
    body: &[u8],
) -> Result<Value, StoreError> {
    let request = parse_action(body)?;
    let id = request
        .id
        .clone()
        .ok_or_else(|| StoreError::new("invalid-request", "request needs an id"))?;
    match action {
        "install" => {
            let digest = request.digest.clone().ok_or_else(|| {
                StoreError::new("invalid-request", "install needs an exact digest")
            })?;
            if let Some((_, existing)) = find_installed(roots, &id) {
                if existing.package_digest == digest {
                    return Err(StoreError::new(
                        "already-installed",
                        format!("{id} {digest} is already installed"),
                    ));
                }
                return Err(StoreError::new(
                    "update-required",
                    format!("{id} is installed at {}; use update", existing.version),
                ));
            }
            let (_, entry, delegation) = verified_entry(options, &id, &digest)?;
            permission_check(None, &entry, request.approve_permissions, "install")?;
            let root = spores_root(roots);
            let (_temp, package, public_key, archive) =
                stage_verified_package(options, &entry, &delegation, &root)?;
            let report = install::install(InstallOptions {
                path: package,
                root,
                allow_unsigned_dev: false,
                provider_roots: Vec::new(),
                composition_cache: None,
                package_public_key: Some(public_key),
                package_archive: Some(archive),
            })
            .map_err(|error| StoreError::new("install-failed", format!("{error:#}")))?;
            Ok(json!({
                "ok": true,
                "action": "install",
                "id": id,
                "target": target_json(options, request.desktop.as_deref().unwrap_or("personal")),
                "report": report,
            }))
        }
        "update" => {
            let digest = request.digest.clone().ok_or_else(|| {
                StoreError::new("invalid-request", "update needs an exact digest")
            })?;
            let Some((root, existing)) = find_installed(roots, &id) else {
                return Err(StoreError::new(
                    "unknown-install",
                    format!("{id} is not installed"),
                ));
            };
            let (_, entry, delegation) = verified_entry(options, &id, &digest)?;
            if existing.package_digest == digest {
                return Err(StoreError::new(
                    "already-current",
                    format!("{id} is already on {digest}"),
                ));
            }
            if crate::install::version_compare(&entry.version, &existing.version)
                .is_some_and(|order| order.is_lt())
            {
                return Err(StoreError::new(
                    "downgrade-refused",
                    format!(
                        "refusing implicit downgrade {} -> {}; use rollback",
                        existing.version, entry.version
                    ),
                ));
            }
            let rows = managed_rows(std::slice::from_ref(&root), options);
            let installed_row = rows
                .iter()
                .find(|row| row.value["id"].as_str() == Some(id.as_str()));
            permission_check(installed_row, &entry, request.approve_permissions, "update")?;
            let (_temp, package, public_key, archive) =
                stage_verified_package(options, &entry, &delegation, &root)?;
            let report = install::update(InstallOptions {
                path: package,
                root: root.clone(),
                allow_unsigned_dev: false,
                provider_roots: Vec::new(),
                composition_cache: None,
                package_public_key: Some(public_key),
                package_archive: Some(archive),
            })
            .map_err(|error| {
                StoreError::new("health-qualification-failed", format!("{error:#}"))
                    .detail(json!({"id": id, "restored": true, "root": root}))
            })?;
            Ok(json!({
                "ok": true,
                "action": "update",
                "id": id,
                "target": target_json(options, request.desktop.as_deref().unwrap_or("personal")),
                "report": report,
            }))
        }
        "rollback" => {
            let Some((root, existing)) = find_installed(roots, &id) else {
                return Err(StoreError::new(
                    "unknown-install",
                    format!("{id} is not installed"),
                ));
            };
            if existing.previous.is_none() {
                return Err(StoreError::new(
                    "no-previous-generation",
                    format!("{id} has no previous generation to roll back to"),
                ));
            }
            let report = install::rollback(&root, &id)
                .map_err(|error| StoreError::new("rollback-failed", format!("{error:#}")))?;
            Ok(json!({
                "ok": true,
                "action": "rollback",
                "id": id,
                "target": target_json(options, request.desktop.as_deref().unwrap_or("personal")),
                "report": report,
            }))
        }
        "uninstall" => {
            let Some((root, _)) = find_installed(roots, &id) else {
                return Err(StoreError::new(
                    "unknown-install",
                    format!("{id} is not installed"),
                ));
            };
            for other in roots {
                let Ok(status) = install::status(other) else {
                    continue;
                };
                for record in status.installs {
                    if record.id == id {
                        continue;
                    }
                    if record
                        .dependencies
                        .iter()
                        .any(|dependency| dependency.id == id)
                    {
                        return Err(StoreError::new(
                            "dependency-required",
                            format!("{} depends on {}", record.id, id),
                        )
                        .detail(json!({"id": id, "dependent": record.id})));
                    }
                }
            }
            let report = install::uninstall(&root, &id)
                .map_err(|error| StoreError::new("uninstall-failed", format!("{error:#}")))?;
            let _ = write_disabled(&root, &id, false);
            Ok(json!({
                "ok": true,
                "action": "uninstall",
                "id": id,
                "target": target_json(options, request.desktop.as_deref().unwrap_or("personal")),
                "user_data_preserved": report.user_data_preserved,
                "report": report,
            }))
        }
        "disable" | "enable" => {
            let Some((root, _)) = find_installed(roots, &id) else {
                return Err(StoreError::new(
                    "unknown-install",
                    format!("{id} is not installed"),
                ));
            };
            write_disabled(&root, &id, action == "disable")?;
            Ok(json!({
                "ok": true,
                "action": action,
                "id": id,
                "disabled": action == "disable",
                "data_preserved": true,
            }))
        }
        "policy" => {
            let mode = request
                .mode
                .as_deref()
                .ok_or_else(|| StoreError::new("invalid-request", "policy needs mode"))?;
            let _ = find_installed(roots, &id).ok_or_else(|| {
                StoreError::new("unknown-install", format!("{id} is not installed"))
            })?;
            set_policy(options, &id, mode)
        }
        other => Err(StoreError::new(
            "invalid-request",
            format!("unknown Store action {other:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_fails_closed_without_an_index_or_operator_key() {
        let options = StoreOptions::default();
        let rows = catalog(&[], &options, "desktop=personal").unwrap();
        assert_eq!(rows["source"]["state"], "offline");
        assert_eq!(rows["source"]["verified"], false);
        assert_eq!(rows["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn unverified_metadata_is_not_a_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.json");
        fs::write(
            &index,
            r#"{"schema":1,"source":"test","checkpoint":{"seq":0,"root":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","signature":""},"entries":[]}"#,
        )
        .unwrap();
        let options = StoreOptions {
            index: Some(index),
            ..StoreOptions::default()
        };
        let rows = catalog(&[], &options, "").unwrap();
        assert_eq!(rows["source"]["verified"], false);
        assert_eq!(rows["source"]["state"], "unverified");
        assert_eq!(rows["entries"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn permission_diff_requires_explicit_approval() {
        let entry = Entry {
            seq: 1,
            kind: EntryKind::Add,
            spore_id: "dev.test.app".into(),
            version: "1.0.0".into(),
            digest: "0".repeat(64),
            package: "ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi".into(),
            listing: None,
            module: None,
            ui: None,
            grants: vec!["soil:http".into()],
            system: None,
            devices: vec![],
            publisher: Some("test".into()),
            publisher_key: Some("A".repeat(40)),
            signature: String::new(),
        };
        let error = permission_check(None, &entry, false, "install").unwrap_err();
        assert_eq!(error.code, "permission-approval-required");
        assert!(permission_check(None, &entry, true, "install").is_ok());
    }
}

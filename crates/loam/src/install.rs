//! Local, atomic Spore/command installation.
//!
//! An install is a verified package copied into a generation directory, with
//! its resource providers composed into `runtime.wasm` and its module warmed
//! before the active package pointer changes. The source tree is never written.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasmtime::Engine;

use crate::{
    command::{
        self, CommandEntry, RUNNER_CAPABILITIES,
        plugin::{self, PluginRegistry},
    },
    spore::{self, Manifest},
};

const LOAM_DIR: &str = ".loam";
const STATE_FILE: &str = "state.json";
const CACHE_DIR: &str = "compositions";
const LOCK_FILE: &str = "install.lock";
const TXN_MARKER: &str = ".loam-txn";
const TXN_SCHEMA: &str = "loam-install-txn-v1";
const PLAN_SCHEMA: &str = "loam.install.plan.v1";
const UNINSTALL_SCHEMA: &str = "loam.install.uninstall.v1";
const DOCTOR_SCHEMA: &str = "loam.install.doctor.v1";
const REPAIR_SCHEMA: &str = "loam.install.repair.v1";

/// Options for one local install.
#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub path: PathBuf,
    pub root: PathBuf,
    pub allow_unsigned_dev: bool,
    pub provider_roots: Vec<PathBuf>,
    pub composition_cache: Option<PathBuf>,
    /// Desktop that owns this install. `None` preserves an existing binding or
    /// records an unscoped/device-local install.
    pub desktop: Option<String>,
}

/// A read-only, typed package lifecycle plan.
#[derive(Debug, Clone, Serialize)]
pub struct InstallPlan {
    pub schema: String,
    pub id: String,
    pub package: String,
    pub root: PathBuf,
    pub version: String,
    pub package_digest: String,
    pub action: String,
    pub desktop: Option<String>,
    pub current_desktop: Option<String>,
    pub current_version: Option<String>,
    pub current_digest: Option<String>,
    pub current_generation: Option<String>,
    pub previous_generation: Option<String>,
    pub health: String,
    pub dependencies: Vec<DependencyPin>,
}

/// What an uninstall removed, without touching user data.
#[derive(Debug, Clone, Serialize)]
pub struct UninstallReport {
    pub schema: String,
    pub id: String,
    pub root: PathBuf,
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    pub removed_link: bool,
    pub removed_generations: usize,
    pub user_data_preserved: bool,
}

/// The exact generation identity that is safe to restore.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KnownGood {
    pub generation: String,
    pub version: String,
    pub package_digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorIssue {
    pub id: Option<String>,
    pub kind: String,
    pub detail: String,
    pub repairable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub schema: String,
    pub root: PathBuf,
    pub ok: bool,
    pub issues: Vec<DoctorIssue>,
    pub abandoned_staging: Vec<String>,
    pub stale_socket: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepairReport {
    pub schema: String,
    pub root: PathBuf,
    pub ok: bool,
    pub actions: Vec<String>,
    pub before: Vec<DoctorIssue>,
    pub remaining: Vec<DoctorIssue>,
    pub original_records: Vec<InstallRecord>,
    pub repaired: Vec<KnownGood>,
    pub receipt: Option<PathBuf>,
    pub user_data_preserved: bool,
}

/// Held for the duration of one root-mutating transaction. The OS releases the
/// lock on process exit, so a crash cannot leave a stale lock behind.
pub(crate) struct RootLock {
    _file: File,
}

/// One exact installed dependency pin read back from the provider registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyPin {
    pub name: String,
    pub id: String,
    pub version: String,
    pub lock_digest: String,
    pub package: PathBuf,
    pub module: PathBuf,
}

/// What an install changed.
#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub id: String,
    pub root: PathBuf,
    pub version: String,
    pub package: String,
    pub package_digest: String,
    pub generation: String,
    pub previous: Option<String>,
    pub composition_key: Option<String>,
    pub warm: bool,
    pub dev: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<DependencyPin>,
}

/// One managed install.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallRecord {
    pub id: String,
    /// Install root this record belongs to. Older records may omit it; status
    /// fills it in from the root it was read from.
    #[serde(default)]
    pub root: PathBuf,
    /// Desktop that owns this install. `None` is a legacy/device-local install.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<String>,
    pub version: String,
    pub package: String,
    pub package_digest: String,
    /// Content key for the active generation (package + composition).
    pub current: String,
    pub previous: Option<String>,
    pub composition_key: Option<String>,
    pub warm: bool,
    pub dev: bool,
    #[serde(default)]
    pub dependencies: Vec<DependencyPin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registration: Option<crate::registration::RegistrationReceipt>,
    pub installed_at: u64,
    /// Set by `loam status` when the active generation or package link is
    /// missing. It is not persisted; a clean status leaves it absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<String>,
}

/// `loam status` output.
#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub roots: Vec<PathBuf>,
    pub installs: Vec<InstallRecord>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    /// Device/global installs. These are the only records a Desktop sees
    /// without an explicit Desktop binding of its own.
    #[serde(default)]
    installs: BTreeMap<String, InstallRecord>,
    /// Per-Desktop bindings, keyed by Desktop then Spore id. Bytes and
    /// generations are shared with the device store above.
    #[serde(default)]
    desktops: BTreeMap<String, BTreeMap<String, InstallRecord>>,
}

impl State {
    fn normalize(&mut self) {
        // Earlier builds wrote Desktop-scoped records into the flat map with a
        // `desktop` field. Move them into the Desktop map so a global install
        // and a Desktop install never shadow one another.
        let migrated: Vec<String> = self
            .installs
            .iter()
            .filter(|(_, record)| record.desktop.is_some())
            .map(|(id, _)| id.clone())
            .collect();
        for id in migrated {
            if let Some(record) = self.installs.remove(&id) {
                let desktop = record.desktop.clone().expect("filtered above");
                self.desktops.entry(desktop).or_default().insert(id, record);
            }
        }
    }

    fn get(&self, desktop: Option<&str>, id: &str) -> Option<&InstallRecord> {
        match desktop {
            Some(desktop) => self.desktops.get(desktop)?.get(id),
            None => self.installs.get(id),
        }
    }

    fn get_mut(&mut self, desktop: Option<&str>, id: &str) -> Option<&mut InstallRecord> {
        match desktop {
            Some(desktop) => self.desktops.get_mut(desktop)?.get_mut(id),
            None => self.installs.get_mut(id),
        }
    }

    fn insert(&mut self, desktop: Option<&str>, record: InstallRecord) {
        match desktop {
            Some(desktop) => {
                self.desktops
                    .entry(desktop.to_owned())
                    .or_default()
                    .insert(record.id.clone(), record);
            }
            None => {
                self.installs.insert(record.id.clone(), record);
            }
        }
    }

    fn remove(&mut self, desktop: Option<&str>, id: &str) -> Option<InstallRecord> {
        match desktop {
            Some(desktop) => {
                let removed = self
                    .desktops
                    .get_mut(desktop)
                    .and_then(|map| map.remove(id));
                if self.desktops.get(desktop).is_some_and(BTreeMap::is_empty) {
                    self.desktops.remove(desktop);
                }
                removed
            }
            None => self.installs.remove(id),
        }
    }

    fn keys(&self) -> Vec<(Option<String>, String)> {
        let mut keys = Vec::new();
        for id in self.installs.keys() {
            keys.push((None, id.clone()));
        }
        for (desktop, records) in &self.desktops {
            for id in records.keys() {
                keys.push((Some(desktop.clone()), id.clone()));
            }
        }
        keys
    }

    fn records(&self) -> impl Iterator<Item = &InstallRecord> {
        self.installs
            .values()
            .chain(self.desktops.values().flat_map(BTreeMap::values))
    }

    fn into_records(self) -> Vec<InstallRecord> {
        let mut records: Vec<InstallRecord> = self.installs.into_values().collect();
        for map in self.desktops.into_values() {
            records.extend(map.into_values());
        }
        records
    }

    /// Which scope owns `id` when the caller did not name one.
    fn resolve_scope(&self, id: &str, desktop: Option<&str>) -> Result<Option<String>> {
        if let Some(desktop) = desktop {
            return Ok(Some(desktop.to_owned()));
        }
        if self.installs.contains_key(id) {
            return Ok(None);
        }
        let matches: Vec<String> = self
            .desktops
            .iter()
            .filter(|(_, records)| records.contains_key(id))
            .map(|(desktop, _)| desktop.clone())
            .collect();
        match matches.as_slice() {
            [] => Ok(None),
            [desktop] => Ok(Some(desktop.clone())),
            many => bail!(
                "{id} is installed for multiple Desktops ({}); pass --desktop",
                many.join(", ")
            ),
        }
    }
}

struct InspectedPackage {
    source: PathBuf,
    is_spore: bool,
    manifest: Option<Manifest>,
    id: String,
    version: String,
    package_digest: String,
    package_dir: String,
    dev: bool,
}

fn inspect_source(options: &InstallOptions) -> Result<InspectedPackage> {
    if !options.path.is_dir() {
        bail!("{} is not a package directory", options.path.display());
    }
    let source = options
        .path
        .canonicalize()
        .with_context(|| format!("resolve {}", options.path.display()))?;
    let is_spore = source.join("spore.toml").is_file() || source.join("spore.soil").is_file();
    let is_command = source.join("command.toml").is_file();
    if !is_spore && !is_command {
        bail!(
            "{} has neither spore.toml nor command.toml",
            source.display()
        );
    }
    if is_spore {
        // Never refresh the lock here: a stale lock is a refusal, not a rewrite.
        spore::check(&source)?;
    }
    let entries = command::package_commands(&source)?;
    let manifest = if is_spore {
        Some(crate::spore::load_source(&source)?)
    } else {
        None
    };
    let (id, version, package_digest, package_dir) =
        identity(&source, manifest.as_ref(), &entries)?;
    let dev = verify_source(&source, is_spore, options.allow_unsigned_dev)?;
    Ok(InspectedPackage {
        source,
        is_spore,
        manifest,
        id,
        version,
        package_digest,
        package_dir,
        dev,
    })
}

pub(crate) fn acquire_root_lock(root: &Path) -> Result<RootLock> {
    let loam_dir = root.join(LOAM_DIR);
    fs::create_dir_all(&loam_dir).with_context(|| format!("create {}", loam_dir.display()))?;
    let path = loam_dir.join(LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open transaction lock {}", path.display()))?;
    file.try_lock().map_err(|_| {
        anyhow::anyhow!(
            "another loam transaction is already running for {}",
            root.display()
        )
    })?;
    Ok(RootLock { _file: file })
}

fn write_txn_marker(staging_root: &Path, root: &Path) -> Result<()> {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let marker = format!(
        "schema={TXN_SCHEMA}\nroot={}\npid={}\nstarted_at_ms={}\n",
        canonical_root.display(),
        std::process::id(),
        now()
    );
    fs::write(staging_root.join(TXN_MARKER), marker)
        .with_context(|| format!("write transaction marker in {}", staging_root.display()))
}

fn read_txn_marker(dir: &Path) -> Option<(String, String)> {
    let metadata = fs::symlink_metadata(dir.join(TXN_MARKER)).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let text = fs::read_to_string(dir.join(TXN_MARKER)).ok()?;
    let mut schema = None;
    let mut root = None;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("schema=") {
            schema = Some(value.to_string());
        } else if let Some(value) = line.strip_prefix("root=") {
            root = Some(value.to_string());
        }
    }
    Some((schema?, root?))
}

/// Remove only staging directories that carry a valid transaction marker for
/// this exact root. Foreign directories and other roots' staging are left
/// untouched. Caller holds the root transaction lock, so a marked directory
/// cannot belong to a live transaction in this root.
fn cleanup_abandoned_staging(root: &Path) -> Result<()> {
    let staging = root.join(LOAM_DIR).join("staging");
    if !staging.is_dir() {
        return Ok(());
    }
    let canonical_root = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .display()
        .to_string();
    for entry in fs::read_dir(&staging).with_context(|| format!("read {}", staging.display()))? {
        let entry = entry?;
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        let Some((schema, marker_root)) = read_txn_marker(&path) else {
            continue;
        };
        if schema == TXN_SCHEMA && marker_root == canonical_root {
            fs::remove_dir_all(&path)
                .with_context(|| format!("clean abandoned staging {}", path.display()))?;
        }
    }
    Ok(())
}

fn remove_managed_link(root: &Path, package: &str, desktop: Option<&str>) -> Result<()> {
    let link = binding_link(root, package, desktop);
    let Ok(metadata) = fs::symlink_metadata(&link) else {
        return Ok(());
    };
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(&link)?;
        let resolved = if target.is_absolute() {
            target
        } else {
            link.parent().unwrap_or(root).join(target)
        };
        let expected = generation_dir(root, package, "");
        if resolved.starts_with(&expected)
            || resolved.starts_with(root.join(LOAM_DIR).join("generations").join(package))
        {
            fs::remove_file(&link)
                .with_context(|| format!("remove managed link {}", link.display()))?;
        }
    }
    if let Some(parent) = link.parent()
        && parent != root
        && fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_none())
    {
        let _ = fs::remove_dir(parent);
    }
    Ok(())
}

#[cfg(feature = "wasi")]
fn qualify_health(
    package: &Path,
    manifest: Option<&Manifest>,
    allow_unsigned_dev: bool,
    provider_roots: &[PathBuf],
) -> Result<()> {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    if !manifest.grants.contains_key("loam:image") {
        return Ok(());
    }
    let providers = if provider_roots.is_empty() {
        PluginRegistry::scan_roots_dev(&default_provider_roots(), allow_unsigned_dev)?
    } else {
        PluginRegistry::scan_roots_dev(provider_roots, allow_unsigned_dev)?
    };
    let plan = crate::image::ImageHostPlan::build(package, &providers)
        .context("build health image plan")?;
    if !plan.refused.is_empty() {
        let refused = plan
            .refused
            .iter()
            .map(|item| format!("{} ({})", item.interface, item.reason))
            .collect::<Vec<_>>()
            .join(", ");
        bail!("health qualification refused imports: {refused}");
    }
    // Packages that need host state the installer does not own are qualified
    // structurally/compositionally instead of starting a fabricated binding.
    let host = plan.host_interfaces();
    if host.iter().any(|interface| {
        interface.starts_with("soil:records") || interface.starts_with("soil:unibus")
    }) {
        return Ok(());
    }
    let actor = "loam-install-health@localhost";
    let mut image = crate::live_image::LiveImage::start(
        &plan,
        None,
        None,
        Some(actor),
        None,
        &crate::live_image::LivePolicy::read_only(),
    )
    .context("health qualification: start native image")?;
    let result = image
        .repl("(call)", Some(actor), None)
        .context("health qualification: probe call failed")?;
    if result
        .get("probe")
        .and_then(serde_json::Value::as_u64)
        .is_none()
    {
        bail!("health qualification: probe returned no value");
    }
    Ok(())
}

#[cfg(not(feature = "wasi"))]
fn qualify_health(
    _package: &Path,
    _manifest: Option<&Manifest>,
    _allow_unsigned_dev: bool,
    _provider_roots: &[PathBuf],
) -> Result<()> {
    Ok(())
}

/// Install a package directory into `root`.
pub fn install(options: InstallOptions) -> Result<InstallReport> {
    install_with_mode(options, false)
}

/// Update an already-installed package from an explicit package path.
pub fn update(options: InstallOptions) -> Result<InstallReport> {
    install_with_mode(options, true)
}

fn install_with_mode(options: InstallOptions, require_existing: bool) -> Result<InstallReport> {
    let desktop = validate_desktop(options.desktop.as_deref())?;
    let inspected = inspect_source(&options)?;
    let _lock = acquire_root_lock(&options.root)?;
    cleanup_abandoned_staging(&options.root)?;
    let state_before = load_state(&options.root)?;
    let existing_before = state_before.get(desktop.as_deref(), &inspected.id).cloned();
    if require_existing && existing_before.is_none() {
        bail!(
            "{} {} is not installed in {} for {}; use apply/install for a new package",
            inspected.id,
            inspected.version,
            options.root.display(),
            desktop.as_deref().unwrap_or("device scope")
        );
    }

    let txn = fresh_txn(&options.root);
    let staging_root = options.root.join(LOAM_DIR).join("staging").join(&txn);
    fs::create_dir_all(&staging_root)
        .with_context(|| format!("create {}", staging_root.display()))?;
    write_txn_marker(&staging_root, &options.root)?;
    let staging_pkg = staging_root.join("pkg");
    fs::create_dir_all(&staging_pkg)
        .with_context(|| format!("create {}", staging_pkg.display()))?;

    type StagedInstall = (String, Option<String>, bool, Vec<DependencyPin>, bool);

    let result = (|| -> Result<StagedInstall> {
        copy_package(&inspected.source, &staging_pkg, inspected.is_spore)?;
        copy_signatures(&inspected.source, &staging_pkg)?;
        let staged_entries = command::package_commands(&staging_pkg)?;
        let providers = if options.provider_roots.is_empty() {
            PluginRegistry::scan_roots_dev(&default_provider_roots(), options.allow_unsigned_dev)?
        } else {
            PluginRegistry::scan_roots_dev(&options.provider_roots, options.allow_unsigned_dev)?
        };
        let cache = options
            .composition_cache
            .clone()
            .unwrap_or_else(|| options.root.join(LOAM_DIR).join(CACHE_DIR));
        let dependencies = match &inspected.manifest {
            Some(manifest) => resolve_dependencies(manifest, &providers)?,
            None => Vec::new(),
        };
        let composition_key = compose(
            &staging_pkg,
            &staged_entries,
            &providers,
            &cache,
            inspected.manifest.as_ref().map(|manifest| &manifest.deps),
        )?;

        let final_package = binding_link(&options.root, &inspected.package_dir, desktop.as_deref());
        for entry in &staged_entries {
            command::warm_entry(entry, &final_package)
                .with_context(|| format!("warm command {}", entry.name))?;
        }
        let generation = generation_key(&inspected.package_digest, composition_key.as_deref());
        let destination = options
            .root
            .join(LOAM_DIR)
            .join("generations")
            .join(&inspected.package_dir)
            .join(&generation);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let created = !destination.exists();
        if created {
            fs::rename(&staging_pkg, &destination)
                .with_context(|| format!("move staged package to {}", destination.display()))?;
        } else {
            fs::remove_dir_all(&staging_pkg)?;
        }
        Ok((
            generation,
            composition_key,
            !staged_entries.is_empty(),
            dependencies,
            created,
        ))
    })();

    let (generation, composition_key, warm, dependencies, created_generation) = match result {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_root);
            return Err(error);
        }
    };
    let _ = fs::remove_dir_all(&staging_root);

    let existing = existing_before;
    let previous = match &existing {
        Some(record) if record.current == generation => record.previous.clone(),
        Some(record) => Some(record.current.clone()),
        None => None,
    };
    let registration = if inspected.is_spore {
        match crate::registration::build(
            &generation_dir(&options.root, &inspected.package_dir, &generation),
            &inspected.id,
            &inspected.version,
            &inspected.package_digest,
            &generation,
            inspected.dev,
        ) {
            Ok(receipt) => Some(receipt),
            Err(error) => {
                if created_generation {
                    let _ = fs::remove_dir_all(generation_dir(
                        &options.root,
                        &inspected.package_dir,
                        &generation,
                    ));
                }
                return Err(error).context(format!(
                    "registration failed for {} {}; installed generation was not activated",
                    inspected.id, inspected.version
                ));
            }
        }
    } else {
        None
    };
    let record = InstallRecord {
        id: inspected.id.clone(),
        root: options.root.clone(),
        desktop: desktop.clone(),
        version: inspected.version.clone(),
        package: inspected.package_dir.clone(),
        package_digest: inspected.package_digest.clone(),
        current: generation.clone(),
        previous,
        composition_key: composition_key.clone(),
        warm,
        dev: inspected.dev,
        dependencies: dependencies.clone(),
        registration,
        installed_at: now(),
        drift: None,
    };
    if let Err(error) = activate(
        &options.root,
        &inspected.package_dir,
        &generation,
        desktop.as_deref(),
    ) {
        if created_generation {
            let _ = fs::remove_dir_all(generation_dir(
                &options.root,
                &inspected.package_dir,
                &generation,
            ));
        }
        return Err(error);
    }
    let health = qualify_health(
        &binding_link(&options.root, &inspected.package_dir, desktop.as_deref()),
        inspected.manifest.as_ref(),
        options.allow_unsigned_dev,
        &options.provider_roots,
    );
    if let Err(error) = health {
        let restore = match &existing {
            Some(old) => activate(
                &options.root,
                &inspected.package_dir,
                &old.current,
                desktop.as_deref(),
            ),
            None => remove_managed_link(&options.root, &inspected.package_dir, desktop.as_deref()),
        };
        if created_generation {
            let _ = fs::remove_dir_all(generation_dir(
                &options.root,
                &inspected.package_dir,
                &generation,
            ));
        }
        return match restore {
            Ok(()) => Err(error).with_context(|| {
                format!(
                    "health qualification failed for {} {}; restored prior generation",
                    inspected.id, inspected.version
                )
            }),
            Err(restore_error) => Err(error).context(format!(
                "health qualification failed for {} {} and prior-generation restore failed: {restore_error:#}",
                inspected.id, inspected.version
            )),
        };
    }
    let mut state = state_before;
    state.insert(desktop.as_deref(), record.clone());
    if let Err(error) = save_state(&options.root, &state) {
        let restore = match &existing {
            Some(old) => activate(
                &options.root,
                &inspected.package_dir,
                &old.current,
                desktop.as_deref(),
            ),
            None => remove_managed_link(&options.root, &inspected.package_dir, desktop.as_deref()),
        };
        if created_generation {
            let _ = fs::remove_dir_all(generation_dir(
                &options.root,
                &inspected.package_dir,
                &generation,
            ));
        }
        let _ = restore;
        return Err(error).with_context(|| "state write failed after activating generation");
    }

    Ok(InstallReport {
        id: inspected.id,
        root: record.root,
        version: record.version,
        package: inspected.package_dir,
        package_digest: record.package_digest,
        generation,
        previous: record.previous,
        composition_key,
        warm,
        dev: record.dev,
        desktop: record.desktop,
        dependencies,
    })
}

fn socket_is_stale(socket: &Path) -> bool {
    if !socket.exists() {
        return false;
    }
    #[cfg(feature = "wasi")]
    {
        match crate::daemon::request(socket, &crate::daemon::Request::Ping) {
            Ok(_) => false,
            Err(error) => error.chain().any(|cause| {
                cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    )
                })
            }),
        }
    }
    #[cfg(not(feature = "wasi"))]
    {
        false
    }
}

fn socket_inside_root(socket: &Path, root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let socket = match socket.canonicalize() {
        Ok(path) => path,
        Err(_) => match (
            socket
                .parent()
                .and_then(|parent| parent.canonicalize().ok()),
            socket.file_name(),
        ) {
            (Some(parent), Some(name)) => parent.join(name),
            _ => return false,
        },
    };
    socket.starts_with(&root)
}

fn abandoned_staging_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let staging = root.join(LOAM_DIR).join("staging");
    if !staging.is_dir() {
        return Ok(Vec::new());
    }
    let canonical_root = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .display()
        .to_string();
    let mut found = Vec::new();
    for entry in fs::read_dir(&staging).with_context(|| format!("read {}", staging.display()))? {
        let entry = entry?;
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            continue;
        }
        if let Some((schema, marker_root)) = read_txn_marker(&path)
            && schema == TXN_SCHEMA
            && marker_root == canonical_root
        {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

/// Validate one generation structurally, against its lock, and (for image
/// packages) through the existing live-image read-only probe.
fn evaluate_generation(
    root: &Path,
    record: &InstallRecord,
    generation: &str,
) -> std::result::Result<KnownGood, (String, String)> {
    let dir = generation_dir(root, &record.package, generation);
    if !dir.is_dir() {
        return Err((
            "missing_payload".to_string(),
            format!("generation missing: {}", dir.display()),
        ));
    }
    let spore_manifest = if dir.join("spore.toml").is_file() || dir.join("spore.soil").is_file() {
        match crate::spore::load_source(&dir) {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                return Err((
                    "corrupt_payload".to_string(),
                    format!("load manifest: {error:#}"),
                ));
            }
        }
    } else {
        None
    };
    let (version, digest) = if let Some(manifest) = spore_manifest.as_ref() {
        let lock = match crate::spore::check(&dir) {
            Ok(lock) => lock,
            Err(error) => {
                let text = format!("{error:#}");
                let kind = if text.starts_with("lock:")
                    && (text.contains("digest") || text.contains("stale"))
                {
                    "digest_mismatch"
                } else {
                    "corrupt_payload"
                };
                return Err((kind.to_string(), text));
            }
        };
        if manifest.spore.id != record.id {
            return Err((
                "identity_mismatch".to_string(),
                format!(
                    "generation manifest id {} does not match record {}",
                    manifest.spore.id, record.id
                ),
            ));
        }
        (manifest.spore.version.clone(), lock.digest)
    } else if dir.join("command.toml").is_file() {
        let entries = match command::package_commands(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                return Err((
                    "corrupt_payload".to_string(),
                    format!("read command package: {error:#}"),
                ));
            }
        };
        let Some(entry) = entries.first() else {
            return Err((
                "corrupt_payload".to_string(),
                "command package declares no commands".to_string(),
            ));
        };
        let digest = match package_digest(&dir) {
            Ok(digest) => digest,
            Err(error) => {
                return Err((
                    "corrupt_payload".to_string(),
                    format!("digest generation: {error:#}"),
                ));
            }
        };
        (entry.version.clone(), digest)
    } else {
        return Err((
            "corrupt_payload".to_string(),
            "generation has no spore.toml, spore.soil or command.toml".to_string(),
        ));
    };
    if let Some(manifest) = spore_manifest.as_ref()
        && let Err(error) = qualify_health(&dir, Some(manifest), record.dev, &[])
    {
        return Err(("health_failed".to_string(), format!("{error:#}")));
    }
    Ok(KnownGood {
        generation: generation.to_string(),
        version,
        package_digest: digest,
    })
}

/// Read-only lifecycle doctor. It never reads a remote catalog and never
/// treats an unmanaged directory or absent local payload as a corrupt install.
pub fn doctor(root: &Path, id: Option<&str>, socket: Option<&Path>) -> Result<DoctorReport> {
    let state = load_state(root)?;
    let mut issues = Vec::new();
    for record in state.records() {
        if id.is_some_and(|wanted| wanted != record.id) {
            continue;
        }
        let link = binding_link(root, &record.package, record.desktop.as_deref());
        match fs::symlink_metadata(&link) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(&link).ok();
                let expected = generation_dir(root, &record.package, &record.current);
                if !link_matches_generation(root, record, &record.current) {
                    issues.push(DoctorIssue {
                        id: Some(record.id.clone()),
                        kind: "link_mismatch".to_string(),
                        detail: format!(
                            "{} points to {:?}, expected {}",
                            link.display(),
                            target,
                            expected.display()
                        ),
                        repairable: true,
                    });
                }
            }
            Ok(_) => {
                issues.push(DoctorIssue {
                    id: Some(record.id.clone()),
                    kind: "unmanaged_directory".to_string(),
                    detail: format!("{} is not a managed symlink", link.display()),
                    repairable: false,
                });
            }
            Err(_) => {
                issues.push(DoctorIssue {
                    id: Some(record.id.clone()),
                    kind: "missing_link".to_string(),
                    detail: format!("managed link {} is missing", link.display()),
                    repairable: true,
                });
            }
        }
        let previous_good = record
            .previous
            .as_deref()
            .is_some_and(|previous| evaluate_generation(root, record, previous).is_ok());
        match evaluate_generation(root, record, &record.current) {
            Ok(known) => {
                if known.version != record.version || known.package_digest != record.package_digest
                {
                    issues.push(DoctorIssue {
                        id: Some(record.id.clone()),
                        kind: "identity_mismatch".to_string(),
                        detail: format!(
                            "record says {} {}, generation says {} {}",
                            record.version,
                            record.package_digest,
                            known.version,
                            known.package_digest
                        ),
                        repairable: true,
                    });
                }
                let generation = generation_dir(root, &record.package, &record.current);
                if crate::registration::declares_exports(&generation) {
                    match crate::registration::build(
                        &generation,
                        &record.id,
                        &known.version,
                        &known.package_digest,
                        &record.current,
                        record.dev,
                    ) {
                        Ok(expected) => {
                            if record.registration.as_ref() != Some(&expected) {
                                issues.push(DoctorIssue {
                                    id: Some(record.id.clone()),
                                    kind: "registration_missing_or_stale".to_string(),
                                    detail: format!(
                                        "{} declares CLI/MCP exports but its managed registration receipt is missing or stale; run loam repair to register them",
                                        record.id
                                    ),
                                    repairable: true,
                                });
                            }
                        }
                        Err(error) => issues.push(DoctorIssue {
                            id: Some(record.id.clone()),
                            kind: "registration_failed".to_string(),
                            detail: format!("{error:#}"),
                            repairable: false,
                        }),
                    }
                }
            }
            Err((kind, detail)) => {
                issues.push(DoctorIssue {
                    id: Some(record.id.clone()),
                    kind,
                    detail,
                    repairable: previous_good,
                });
            }
        }
    }
    let abandoned = abandoned_staging_dirs(root)?;
    for path in &abandoned {
        issues.push(DoctorIssue {
            id: None,
            kind: "abandoned_transaction".to_string(),
            detail: path.display().to_string(),
            repairable: true,
        });
    }
    let stale_socket = socket.is_some_and(socket_is_stale);
    Ok(DoctorReport {
        schema: DOCTOR_SCHEMA.to_string(),
        root: root.to_path_buf(),
        ok: issues.is_empty(),
        issues,
        abandoned_staging: abandoned
            .into_iter()
            .map(|path| path.display().to_string())
            .collect(),
        stale_socket,
    })
}

/// Explicit repair path. Only managed state/link/staging/socket paths are
/// touched; unmanaged directories and user data are preserved, and a repair
/// receipt records the exact before/after known-good identity.
pub fn repair(root: &Path, id: Option<&str>, socket: Option<&Path>) -> Result<RepairReport> {
    let _lock = acquire_root_lock(root)?;
    let before = doctor(root, id, socket)?;
    let state_before = load_state(root)?;
    let original_records = state_before
        .records()
        .filter(|record| id.is_none_or(|wanted| wanted == record.id))
        .cloned()
        .collect::<Vec<_>>();
    let mut actions = Vec::new();
    let abandoned = abandoned_staging_dirs(root)?;
    if !abandoned.is_empty() {
        cleanup_abandoned_staging(root)?;
        actions.push(format!("clean_abandoned_staging:{}", abandoned.len()));
    }
    let mut state = state_before;
    let mut repaired = Vec::new();
    let mut remaining = Vec::new();
    let keys = state
        .keys()
        .into_iter()
        .filter(|(_, key)| id.is_none_or(|wanted| wanted == key))
        .collect::<Vec<_>>();
    for (desktop, install_id) in keys {
        let record = state
            .get(desktop.as_deref(), &install_id)
            .expect("key came from state")
            .clone();
        let link = binding_link(root, &record.package, desktop.as_deref());
        if let Ok(metadata) = fs::symlink_metadata(&link)
            && !metadata.file_type().is_symlink()
            && metadata.is_dir()
        {
            actions.push(format!("refuse_unmanaged_directory:{install_id}"));
            remaining.push(DoctorIssue {
                id: Some(install_id),
                kind: "unmanaged_directory".to_string(),
                detail: format!("{} is a real directory; not overwriting", link.display()),
                repairable: false,
            });
            continue;
        }
        let link_ok = fs::symlink_metadata(&link)
            .ok()
            .filter(|metadata| metadata.file_type().is_symlink())
            .is_some_and(|_| link_matches_generation(root, &record, &record.current));
        match evaluate_generation(root, &record, &record.current) {
            Ok(known) => {
                if known.version != record.version || known.package_digest != record.package_digest
                {
                    if let Some(current) = state.get_mut(desktop.as_deref(), &install_id) {
                        current.version = known.version.clone();
                        current.package_digest = known.package_digest.clone();
                    }
                    actions.push(format!(
                        "update_identity:{install_id}:{}->{}",
                        record.version, known.version
                    ));
                    repaired.push(known.clone());
                }
                if !link_ok {
                    activate(root, &record.package, &record.current, desktop.as_deref())?;
                    actions.push(format!("relink_current:{install_id}:{}", record.current));
                    if !repaired.contains(&known) {
                        repaired.push(known.clone());
                    }
                }
                let generation = generation_dir(root, &record.package, &record.current);
                if crate::registration::declares_exports(&generation) {
                    match crate::registration::build(
                        &generation,
                        &record.id,
                        &known.version,
                        &known.package_digest,
                        &record.current,
                        record.dev,
                    ) {
                        Ok(expected) => {
                            let changed = state
                                .get(desktop.as_deref(), &install_id)
                                .and_then(|current| current.registration.as_ref())
                                != Some(&expected);
                            if changed {
                                if let Some(current) =
                                    state.get_mut(desktop.as_deref(), &install_id)
                                {
                                    current.registration = Some(expected);
                                }
                                actions.push(format!("register_exports:{install_id}"));
                            }
                        }
                        Err(error) => {
                            actions.push(format!("registration_failed:{install_id}"));
                            remaining.push(DoctorIssue {
                                id: Some(install_id.clone()),
                                kind: "registration_failed".to_string(),
                                detail: format!("{error:#}"),
                                repairable: false,
                            });
                        }
                    }
                }
            }
            Err((kind, detail)) => {
                let mut restored = false;
                if let Some(previous) = record.previous.clone()
                    && let Ok(known) = evaluate_generation(root, &record, &previous)
                {
                    activate(root, &record.package, &previous, desktop.as_deref())?;
                    if let Some(current) = state.get_mut(desktop.as_deref(), &install_id) {
                        current.current = previous.clone();
                        current.previous = Some(record.current.clone());
                        current.version = known.version.clone();
                        current.package_digest = known.package_digest.clone();
                        current.installed_at = now();
                    }
                    let generation = generation_dir(root, &record.package, &previous);
                    if crate::registration::declares_exports(&generation) {
                        match crate::registration::build(
                            &generation,
                            &record.id,
                            &known.version,
                            &known.package_digest,
                            &previous,
                            record.dev,
                        ) {
                            Ok(expected) => {
                                if let Some(current) =
                                    state.get_mut(desktop.as_deref(), &install_id)
                                {
                                    current.registration = Some(expected);
                                }
                                actions.push(format!("register_exports:{install_id}"));
                            }
                            Err(error) => {
                                actions.push(format!("registration_failed:{install_id}"));
                                remaining.push(DoctorIssue {
                                    id: Some(install_id.clone()),
                                    kind: "registration_failed".to_string(),
                                    detail: format!("{error:#}"),
                                    repairable: false,
                                });
                            }
                        }
                    }
                    actions.push(format!(
                        "restore_previous_known_good:{install_id}:{previous}"
                    ));
                    repaired.push(known);
                    restored = true;
                }
                if !restored {
                    actions.push(format!("no_known_good:{install_id}"));
                    remaining.push(DoctorIssue {
                        id: Some(install_id),
                        kind,
                        detail,
                        repairable: false,
                    });
                }
            }
        }
    }
    save_state(root, &state)?;
    let mut stale_socket = false;
    if let Some(socket) = socket {
        stale_socket = socket_is_stale(socket);
        if stale_socket {
            if socket_inside_root(socket, root) {
                fs::remove_file(socket)
                    .with_context(|| format!("remove stale socket {}", socket.display()))?;
                actions.push(format!("remove_stale_socket:{}", socket.display()));
            } else {
                actions.push(format!("reported_stale_socket:{}", socket.display()));
            }
        }
    }
    let remaining_issues = doctor(root, id, socket)?.issues;
    let receipt_dir = root.join(LOAM_DIR).join("receipts");
    fs::create_dir_all(&receipt_dir)?;
    let receipt = receipt_dir.join(format!("repair-{}.json", now()));
    let receipt_doc = serde_json::json!({
        "schema": REPAIR_SCHEMA,
        "root": root,
        "at_ms": now(),
        "original_records": original_records,
        "before": before.issues,
        "actions": actions,
        "repaired": repaired,
        "remaining": remaining_issues,
        "stale_socket": stale_socket,
        "user_data_preserved": true,
    });
    fs::write(&receipt, serde_json::to_vec_pretty(&receipt_doc)?)
        .with_context(|| format!("write repair receipt {}", receipt.display()))?;
    Ok(RepairReport {
        schema: REPAIR_SCHEMA.to_string(),
        root: root.to_path_buf(),
        ok: remaining_issues.is_empty(),
        actions,
        before: before.issues,
        remaining: remaining_issues,
        original_records,
        repaired,
        receipt: Some(receipt),
        user_data_preserved: true,
    })
}

fn compare_versions(left: &str, right: &str) -> Option<std::cmp::Ordering> {
    let parse = |value: &str| -> Option<Vec<u64>> {
        value
            .split('.')
            .map(|part| part.parse::<u64>().ok())
            .collect()
    };
    let mut left = parse(left)?;
    let mut right = parse(right)?;
    let length = left.len().max(right.len());
    left.resize(length, 0);
    right.resize(length, 0);
    Some(left.cmp(&right))
}

/// Build a typed, read-only lifecycle plan from the source and current state.
pub fn plan(options: &InstallOptions) -> Result<InstallPlan> {
    let requested_desktop = validate_desktop(options.desktop.as_deref())?;
    let inspected = inspect_source(options)?;
    let providers = if options.provider_roots.is_empty() {
        PluginRegistry::scan_roots_dev(&default_provider_roots(), options.allow_unsigned_dev)?
    } else {
        PluginRegistry::scan_roots_dev(&options.provider_roots, options.allow_unsigned_dev)?
    };
    let dependencies = match &inspected.manifest {
        Some(manifest) => resolve_dependencies(manifest, &providers)?,
        None => Vec::new(),
    };
    let state = load_state(&options.root)?;
    let desktop = requested_desktop;
    let existing = state.get(desktop.as_deref(), &inspected.id);
    let action = match existing {
        None => "install",
        Some(record) if record.package_digest == inspected.package_digest => "reinstall",
        Some(record) => match compare_versions(&inspected.version, &record.version) {
            Some(std::cmp::Ordering::Less) => "downgrade",
            _ => "update",
        },
    };
    let health = if inspected
        .manifest
        .as_ref()
        .is_some_and(|manifest| manifest.grants.contains_key("loam:image"))
    {
        "image-probe"
    } else {
        "stage-validation"
    };
    Ok(InstallPlan {
        schema: PLAN_SCHEMA.to_string(),
        id: inspected.id,
        package: inspected.package_dir,
        root: options.root.clone(),
        version: inspected.version,
        package_digest: inspected.package_digest,
        action: action.to_string(),
        desktop,
        current_desktop: existing.and_then(|record| record.desktop.clone()),
        current_version: existing.map(|record| record.version.clone()),
        current_digest: existing.map(|record| record.package_digest.clone()),
        current_generation: existing.map(|record| record.current.clone()),
        previous_generation: existing.and_then(|record| record.previous.clone()),
        health: health.to_string(),
        dependencies,
    })
}

/// Remove a managed install and its managed generations while preserving all
/// other root data. Unmanaged real directories are never deleted.
pub fn uninstall(root: &Path, id: &str) -> Result<UninstallReport> {
    uninstall_scoped(root, id, None)
}

/// Remove one Desktop's binding, or a device/global install when `desktop` is
/// omitted. Shared generations stay until no binding references the package.
pub fn uninstall_scoped(root: &Path, id: &str, desktop: Option<&str>) -> Result<UninstallReport> {
    uninstall_at(root, id, desktop, false)
}

/// Remove a device/global install explicitly, without falling back to a
/// Desktop binding that happens to carry the same id.
pub fn uninstall_device(root: &Path, id: &str) -> Result<UninstallReport> {
    uninstall_at(root, id, None, true)
}

fn uninstall_at(
    root: &Path,
    id: &str,
    desktop: Option<&str>,
    device_only: bool,
) -> Result<UninstallReport> {
    let _lock = acquire_root_lock(root)?;
    let desktop = validate_desktop(desktop)?;
    let mut state = load_state(root)?;
    let resolved = if device_only {
        if !state.installs.contains_key(id) {
            bail!("no device/global install {id:?}");
        }
        None
    } else {
        state.resolve_scope(id, desktop.as_deref())?
    };
    let record = state
        .get(resolved.as_deref(), id)
        .cloned()
        .with_context(|| format!("unknown install {id:?}"))?;
    let desktop = record.desktop.clone();
    let link = binding_link(root, &record.package, desktop.as_deref());
    let mut removed_link = false;
    if let Ok(metadata) = fs::symlink_metadata(&link) {
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&link)?;
            let resolved_target = if target.is_absolute() {
                target.clone()
            } else {
                link.parent().unwrap_or(root).join(&target)
            };
            let expected = root
                .join(LOAM_DIR)
                .join("generations")
                .join(&record.package);
            let resolved_target = resolved_target.canonicalize().unwrap_or(resolved_target);
            let expected = expected.canonicalize().unwrap_or(expected);
            if !resolved_target.starts_with(&expected) {
                bail!(
                    "refusing to uninstall {}: managed link {} points to unmanaged target {}",
                    record.id,
                    link.display(),
                    target.display()
                );
            }
            fs::remove_file(&link)
                .with_context(|| format!("remove managed link {}", link.display()))?;
            removed_link = true;
            if let Some(parent) = link.parent()
                && parent != root
                && fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_none())
            {
                let _ = fs::remove_dir(parent);
            }
        } else if metadata.is_dir() {
            bail!(
                "{} is a real directory; refusing to uninstall unmanaged package",
                link.display()
            );
        } else {
            bail!(
                "{} is not a managed package link; refusing to remove it",
                link.display()
            );
        }
    }
    let shared = state.records().any(|other| {
        other.package == record.package
            && !(other.id == record.id && other.desktop == record.desktop)
    });
    let generations = root
        .join(LOAM_DIR)
        .join("generations")
        .join(&record.package);
    let mut removed_generations = 0;
    if !shared && let Ok(metadata) = fs::symlink_metadata(&generations) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            bail!(
                "refusing to remove unmanaged generation path {}",
                generations.display()
            );
        }
        removed_generations = fs::read_dir(&generations)
            .map(|entries| entries.flatten().count())
            .unwrap_or(0);
        fs::remove_dir_all(&generations)
            .with_context(|| format!("remove generations {}", generations.display()))?;
    }
    state.remove(resolved.as_deref(), id);
    save_state(root, &state)?;
    Ok(UninstallReport {
        schema: UNINSTALL_SCHEMA.to_string(),
        id: record.id,
        root: root.to_path_buf(),
        package: record.package,
        desktop: record.desktop,
        removed_link,
        removed_generations,
        user_data_preserved: true,
    })
}

/// Package directory names installed in dev mode for one root. Used by the
/// plugin registry so an installed dev package does not require the flag again.
pub(crate) fn dev_packages(root: &Path) -> Result<std::collections::BTreeSet<String>> {
    let state = load_state(root)?;
    Ok(state
        .records()
        .filter(|record| record.dev)
        .map(|record| record.package.clone())
        .collect())
}

/// Read the installed state for one root.
pub fn status(root: &Path) -> Result<StatusReport> {
    status_roots(&[root.to_path_buf()])
}

/// Read the installed state for several roots, in the order given.
pub fn status_roots(roots: &[PathBuf]) -> Result<StatusReport> {
    let mut installs = Vec::new();
    for root in roots {
        let state = load_state(root)?;
        for mut record in state.into_records() {
            if record.root.as_os_str().is_empty() {
                record.root = root.clone();
            }
            record.drift = drift(root, &record);
            installs.push(record);
        }
    }
    installs.sort_by(|left, right| {
        left.desktop
            .cmp(&right.desktop)
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(StatusReport {
        roots: roots.to_vec(),
        installs,
    })
}

/// Read only installs bound to one Desktop across the given roots.
pub fn status_for_desktop(roots: &[PathBuf], desktop: &str) -> Result<StatusReport> {
    let desktop = validate_desktop(Some(desktop))?.context("Desktop id is required")?;
    let mut report = status_roots(roots)?;
    report
        .installs
        .retain(|record| record.desktop.as_deref() == Some(desktop.as_str()));
    Ok(report)
}

/// Switch an install back to its previous generation.
pub fn rollback(root: &Path, id: &str) -> Result<InstallReport> {
    rollback_scoped(root, id, None)
}

/// Roll back one Desktop's binding, or a device/global install when `desktop`
/// is omitted.
pub fn rollback_scoped(root: &Path, id: &str, desktop: Option<&str>) -> Result<InstallReport> {
    rollback_at(root, id, desktop, false)
}

/// Roll back a device/global install explicitly.
pub fn rollback_device(root: &Path, id: &str) -> Result<InstallReport> {
    rollback_at(root, id, None, true)
}

fn rollback_at(
    root: &Path,
    id: &str,
    desktop: Option<&str>,
    device_only: bool,
) -> Result<InstallReport> {
    let _lock = acquire_root_lock(root)?;
    let desktop = validate_desktop(desktop)?;
    let mut state = load_state(root)?;
    let resolved = if device_only {
        if !state.installs.contains_key(id) {
            bail!("no device/global install {id:?}");
        }
        None
    } else {
        state.resolve_scope(id, desktop.as_deref())?
    };
    let record = state
        .get(resolved.as_deref(), id)
        .cloned()
        .with_context(|| format!("unknown install {id:?}"))?;
    let previous = record
        .previous
        .clone()
        .with_context(|| format!("install {id:?} has no previous generation"))?;
    let previous_package = generation_dir(root, &record.package, &previous);
    if !previous_package.is_dir() {
        bail!(
            "previous generation is missing: {}",
            previous_package.display()
        );
    }
    let entries = command::package_commands(&previous_package)?;
    // A generation carries the package bytes and manifest it was installed
    // from, so rollback can restore the identity that belongs to that
    // generation instead of retaining the newer record's version/digest.
    let previous_manifest = if previous_package.join("spore.toml").is_file() {
        Some(crate::spore::load_source(&previous_package)?)
    } else {
        None
    };
    let (_, previous_version, previous_digest, _) =
        identity(&previous_package, previous_manifest.as_ref(), &entries)?;
    let previous_composition = fs::read_to_string(previous_package.join("runtime.key"))
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let final_package = binding_link(root, &record.package, record.desktop.as_deref());
    for entry in &entries {
        command::warm_entry(entry, &final_package)
            .with_context(|| format!("warm rollback command {}", entry.name))?;
    }
    let registration = if previous_package.join("spore.toml").is_file()
        || previous_package.join("spore.soil").is_file()
    {
        Some(crate::registration::build(
            &previous_package,
            &record.id,
            &previous_version,
            &previous_digest,
            &previous,
            record.dev,
        )?)
    } else {
        None
    };
    activate(root, &record.package, &previous, record.desktop.as_deref())?;

    let rolled_back = InstallRecord {
        current: previous.clone(),
        previous: Some(record.current.clone()),
        version: previous_version,
        package_digest: previous_digest,
        composition_key: previous_composition,
        warm: !entries.is_empty(),
        registration,
        installed_at: now(),
        drift: None,
        ..record
    };
    state.insert(resolved.as_deref(), rolled_back.clone());
    save_state(root, &state)?;

    Ok(InstallReport {
        id: id.to_string(),
        root: rolled_back.root,
        version: rolled_back.version,
        package: rolled_back.package,
        package_digest: rolled_back.package_digest,
        generation: previous,
        previous: rolled_back.previous,
        composition_key: rolled_back.composition_key,
        warm: rolled_back.warm,
        dev: rolled_back.dev,
        desktop: rolled_back.desktop,
        dependencies: rolled_back.dependencies,
    })
}

fn identity(
    source: &Path,
    manifest: Option<&Manifest>,
    entries: &[CommandEntry],
) -> Result<(String, String, String, String)> {
    let (id, version, package_digest, name) = if let Some(manifest) = manifest {
        let lock = spore::check(source)?;
        (
            manifest.spore.id.clone(),
            manifest.spore.version.clone(),
            lock.digest,
            manifest.spore.name.clone(),
        )
    } else {
        let entry = entries
            .first()
            .with_context(|| format!("{} declares no commands", source.display()))?;
        let digest = package_digest(source)?;
        (
            entry.name.clone(),
            entry.version.clone(),
            digest,
            source
                .file_name()
                .and_then(|name| name.to_str())
                .context("package directory has no UTF-8 name")?
                .to_string(),
        )
    };
    Ok((
        id,
        version,
        package_digest,
        safe_component(&name).context("package name is not a safe directory name")?,
    ))
}

fn package_digest(root: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    for (path, bytes) in spore::collect(root)? {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn copy_signatures(source: &Path, destination: &Path) -> Result<()> {
    let dir = source.join(spore::SIGNATURE_DIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    let out = destination.join(spore::SIGNATURE_DIR);
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "asc") {
            fs::create_dir_all(&out)?;
            fs::copy(&path, out.join(entry.file_name()))
                .with_context(|| format!("copy signature {}", path.display()))?;
        }
    }
    Ok(())
}

fn verify_source(source: &Path, is_spore: bool, allow_unsigned_dev: bool) -> Result<bool> {
    let signatures = signatures(source)?;
    if allow_unsigned_dev {
        // `dev` means "not signed", not "the caller passed the flag". A signed
        // package installed with the flag still carries its signature.
        return Ok(signatures.is_empty());
    }
    if signatures.is_empty() {
        bail!("package is unsigned; pass --allow-unsigned-dev for a local development install");
    }
    if !is_spore {
        bail!(
            "command packages cannot be signed yet; use --allow-unsigned-dev for this local install"
        );
    }
    let archive = spore::pack_locked(source)?;
    let temp = tempfile::NamedTempFile::new()?;
    fs::write(temp.path(), archive)?;
    for signature in signatures {
        spore::verify_signature(temp.path(), &signature, None, None)
            .with_context(|| format!("verify {}", signature.display()))?;
    }
    Ok(false)
}

fn signatures(source: &Path) -> Result<Vec<PathBuf>> {
    let dir = source.join(spore::SIGNATURE_DIR);
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(out);
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "asc") {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

fn copy_package(source: &Path, destination: &Path, is_spore: bool) -> Result<()> {
    for (path, bytes) in spore::collect(source)? {
        if path == "runtime.wasm" || path == "runtime.key" || path.starts_with(".warm/") {
            continue;
        }
        let target = destination.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, bytes).with_context(|| format!("write {}", target.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = fs::metadata(source.join(&path)) {
                let mode = metadata.permissions().mode();
                if mode & 0o111 != 0 {
                    fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o755))?;
                }
            }
        }
    }
    if is_spore {
        let lock = source.join(spore::LOCK_NAME);
        fs::copy(&lock, destination.join(spore::LOCK_NAME))
            .with_context(|| format!("copy {}", lock.display()))?;
    }
    Ok(())
}

fn dependency_candidates<'a>(
    name: &str,
    providers: &'a PluginRegistry,
) -> Vec<&'a crate::command::plugin::PluginEntry> {
    let mut seen = BTreeSet::new();
    providers
        .entries()
        .filter(|entry| entry.id == name || entry.name == name)
        .filter(|entry| seen.insert(entry.package.clone()))
        .collect()
}

fn resolve_dependencies(
    manifest: &Manifest,
    providers: &PluginRegistry,
) -> Result<Vec<DependencyPin>> {
    let mut pins = Vec::new();
    for (name, version) in &manifest.deps {
        let candidates = dependency_candidates(name, providers);
        match candidates.as_slice() {
            [] => bail!(
                "missing dependency {name} {version}; searched {}",
                provider_roots(providers)
            ),
            [entry] if entry.version != *version => bail!(
                "dependency {name} requires {version}, installed {} {} (dependency pin mismatch)",
                entry.id,
                entry.version
            ),
            [entry] => pins.push(DependencyPin {
                name: name.clone(),
                id: entry.id.clone(),
                version: entry.version.clone(),
                lock_digest: entry.lock_digest.clone(),
                package: entry.package.clone(),
                module: entry.module.clone(),
            }),
            entries => bail!(
                "ambiguous dependency {name}: {} installed packages match ({})",
                entries.len(),
                entries
                    .iter()
                    .map(|entry| format!(
                        "{} {} at {}",
                        entry.id,
                        entry.version,
                        entry.package.display()
                    ))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        }
    }
    let mut visiting = BTreeSet::new();
    visiting.insert(manifest.spore.id.clone());
    let mut done = BTreeSet::new();
    check_dependency_cycles(&manifest.deps, providers, &mut visiting, &mut done)?;
    Ok(pins)
}

fn check_dependency_cycles(
    deps: &BTreeMap<String, String>,
    providers: &PluginRegistry,
    visiting: &mut BTreeSet<String>,
    done: &mut BTreeSet<String>,
) -> Result<()> {
    for name in deps.keys() {
        for entry in dependency_candidates(name, providers) {
            if visiting.contains(&entry.id) {
                bail!("dependency cycle involving {}", entry.id);
            }
            if done.contains(&entry.id) {
                continue;
            }
            let manifest = crate::spore::load_source(&entry.package)
                .with_context(|| format!("read dependency manifest {}", entry.package.display()))?;
            visiting.insert(entry.id.clone());
            check_dependency_cycles(&manifest.deps, providers, visiting, done)?;
            visiting.remove(&entry.id);
            done.insert(entry.id.clone());
        }
    }
    Ok(())
}

fn ambiguous_provider<'a>(
    providers: &'a PluginRegistry,
    import: &str,
) -> Option<&'a crate::command::plugin::PluginRefusal> {
    let marker = format!("{import} is already provided by");
    providers
        .refused()
        .iter()
        .find(|refusal| refusal.reason.starts_with(&marker))
}

fn compose(
    package: &Path,
    entries: &[CommandEntry],
    providers: &PluginRegistry,
    cache: &Path,
    deps: Option<&BTreeMap<String, String>>,
) -> Result<Option<String>> {
    let mut current_deps = deps.cloned().unwrap_or_default();
    let mut needs_composition = false;
    for entry in entries {
        for import in imports(&entry.module)? {
            if let Some(refusal) = ambiguous_provider(providers, &import) {
                bail!("ambiguous provider for {import}: {}", refusal.reason);
            }
            if let Some(provider) = providers.resolve(&import, &current_deps)? {
                // A sidecar-backed adapter is still a wasm provider; its
                // adapter can be linked at runtime, and that keeps the
                // consumer's import in the module so the runner can find the
                // provider's sidecar. Do not bake it into runtime.wasm.
                if provider.native.is_none() {
                    needs_composition = true;
                }
            } else if !host_import(&import) {
                bail!("{}", missing_provider(providers, &import));
            }
        }
    }
    if !needs_composition {
        remove_runtime(package)?;
        return Ok(None);
    }
    if entries.len() != 1 {
        bail!("resource-importing Spores with more than one command are not supported yet");
    }
    let entry = &entries[0];
    let mut current = entry.module.clone();
    let mut keys = Vec::new();
    let mut seen = Vec::new();
    let mut step = 0;
    // A provider can introduce imports of its own. Compose until the current
    // module has no wasm providers left; only then is the transitive closure
    // complete. A fixed iteration of the original import list left a wrapper
    // with unresolved adapter imports.
    loop {
        let mut chosen: Option<(String, std::path::PathBuf)> = None;
        for import in imports(&current)? {
            if let Some(refusal) = ambiguous_provider(providers, &import) {
                bail!("ambiguous provider for {import}: {}", refusal.reason);
            }
            if let Some(provider) = providers.resolve(&import, &current_deps)? {
                if provider.native.is_none() {
                    current_deps = provider.deps.clone();
                    chosen = Some((import, provider.module.clone()));
                    break;
                }
            } else if !host_import(&import) {
                bail!("{}", missing_provider(providers, &import));
            }
        }
        let Some((import, provider_module)) = chosen else {
            break;
        };
        // A provider may import the interface it exports (a self-hosting
        // adapter). Once that pair has been composed, composing it again is a
        // cycle, not progress.
        let pair = (import.clone(), provider_module.clone());
        if seen.contains(&pair) {
            break;
        }
        seen.push(pair);
        let next = package.join(format!(".compose-{step}.wasm"));
        keys.push(plugin::composition_key(
            &current,
            &provider_module,
            &import,
        )?);
        plugin::compose_cached(&current, &provider_module, &import, cache, &next)?;
        current = next;
        step += 1;
        if step > 64 {
            bail!("composition did not converge after 64 providers");
        }
    }
    let runtime = package.join("runtime.wasm");
    fs::copy(&current, &runtime).with_context(|| format!("write {}", runtime.display()))?;
    for index in 0..step {
        let _ = fs::remove_file(package.join(format!(".compose-{index}.wasm")));
    }
    let key = composite_key(&keys);
    fs::write(package.join("runtime.key"), format!("{key}\n"))?;
    Ok(Some(key))
}

fn imports(module: &Path) -> Result<Vec<String>> {
    let config = crate::wasmtime_config();
    let engine = Engine::new(&config)?;
    let component = wasmtime::component::Component::from_file(&engine, module)
        .map_err(|error| anyhow::anyhow!("read component {}: {error}", module.display()))?;
    Ok(component
        .component_type()
        .imports(&engine)
        .map(|(name, _)| name.to_string())
        .collect())
}

fn host_import(import: &str) -> bool {
    import.starts_with("wasi:")
        || RUNNER_CAPABILITIES
            .iter()
            .any(|cap| import == *cap || import.starts_with(&format!("{cap}/")))
}

fn default_provider_roots() -> Vec<PathBuf> {
    let command_root = std::env::var_os("FUNGOS_COMMAND_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".local/share/fungos/commands")
        });
    vec![crate::command::spore_root(command_root)]
}

fn missing_provider(providers: &PluginRegistry, import: &str) -> String {
    if let Some(refusal) = providers
        .refused()
        .iter()
        .find(|refusal| refusal.reason.contains(import))
    {
        return format!("provider for {import} is refused: {}", refusal.reason);
    }
    format!(
        "no provider for {import}; searched {}",
        provider_roots(providers)
    )
}

fn provider_roots(providers: &PluginRegistry) -> String {
    let roots = providers.roots();
    if roots.is_empty() {
        "no plugin roots".to_string()
    } else {
        roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn composite_key(keys: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"loam-runtime-key-v1\0");
    for key in keys {
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
    }
    format!("{:x}", hasher.finalize())
}

fn remove_runtime(package: &Path) -> Result<()> {
    for name in ["runtime.wasm", "runtime.key"] {
        let path = package.join(name);
        if path.exists() {
            fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
        }
    }
    Ok(())
}

fn generation_key(package_digest: &str, composition_key: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(package_digest.as_bytes());
    hasher.update(b"\0");
    hasher.update(composition_key.unwrap_or("none").as_bytes());
    format!("{:x}", hasher.finalize())
}

fn drift(root: &Path, record: &InstallRecord) -> Option<String> {
    let generation = generation_dir(root, &record.package, &record.current);
    if !generation.is_dir() {
        return Some(format!("generation missing: {}", generation.display()));
    }
    let link = binding_link(root, &record.package, record.desktop.as_deref());
    if !link.is_dir() {
        return Some(format!("package path missing: {}", link.display()));
    }
    if record.composition_key.is_some() && !generation.join("runtime.wasm").is_file() {
        return Some(format!(
            "composed runtime missing: {}",
            generation.join("runtime.wasm").display()
        ));
    }
    None
}

fn generation_dir(root: &Path, package: &str, generation: &str) -> PathBuf {
    root.join(LOAM_DIR)
        .join("generations")
        .join(package)
        .join(generation)
}

fn activate(root: &Path, package: &str, generation: &str, desktop: Option<&str>) -> Result<()> {
    let link = binding_link(root, package, desktop);
    if let Ok(metadata) = fs::symlink_metadata(&link)
        && metadata.is_dir()
        && !metadata.file_type().is_symlink()
    {
        bail!(
            "{} is a real directory; refusing to replace an unmanaged package",
            link.display()
        );
    }
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    let target = binding_target(package, generation, desktop);
    let parent = link.parent().unwrap_or(root);
    let temp = parent.join(format!(".loam-swap-{}-{}", std::process::id(), now()));
    let _ = fs::remove_file(&temp);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &temp)?;
    #[cfg(not(unix))]
    bail!("atomic local installs currently require Unix symlinks");
    fs::rename(&temp, &link).with_context(|| format!("activate {}", link.display()))?;
    Ok(())
}

fn state_path(root: &Path) -> PathBuf {
    root.join(LOAM_DIR).join(STATE_FILE)
}

fn load_state(root: &Path) -> Result<State> {
    let path = state_path(root);
    match fs::read(&path) {
        Ok(bytes) => {
            let mut state: State = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            state.normalize();
            Ok(state)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn save_state(root: &Path, state: &State) -> Result<()> {
    let path = state_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = root
        .join(LOAM_DIR)
        .join(format!(".state-{}-{}.tmp", std::process::id(), now()));
    let bytes = serde_json::to_vec_pretty(state)?;
    {
        let mut file = File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temp, &path).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn fresh_txn(_root: &Path) -> String {
    format!("{}-{}", std::process::id(), now())
}

fn binding_link(root: &Path, package: &str, desktop: Option<&str>) -> PathBuf {
    match desktop {
        Some(desktop) => root.join("desktops").join(desktop).join(package),
        None => root.join(package),
    }
}

fn binding_target(package: &str, generation: &str, desktop: Option<&str>) -> PathBuf {
    let generations = Path::new(LOAM_DIR)
        .join("generations")
        .join(package)
        .join(generation);
    match desktop {
        Some(_) => Path::new("../..").join(generations),
        None => generations,
    }
}

fn link_matches_generation(root: &Path, record: &InstallRecord, generation: &str) -> bool {
    let link = binding_link(root, &record.package, record.desktop.as_deref());
    let Ok(target) = fs::read_link(&link) else {
        return false;
    };
    let resolved = if target.is_absolute() {
        target
    } else {
        link.parent().unwrap_or(root).join(target)
    };
    let expected = generation_dir(root, &record.package, generation);
    match (resolved.canonicalize(), expected.canonicalize()) {
        (Ok(resolved), Ok(expected)) => resolved == expected,
        _ => resolved == expected,
    }
}

/// The Desktop a plain `loam install` targets when no flag or environment
/// selects one. Explicit `--global` is how a caller asks for device scope.
#[must_use]
pub fn default_desktop() -> String {
    std::env::var("MUSH_DESKTOP")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "personal".to_owned())
}

fn validate_desktop(desktop: Option<&str>) -> Result<Option<String>> {
    let Some(desktop) = desktop else {
        return Ok(None);
    };
    if desktop.is_empty()
        || desktop.len() > 64
        || desktop == "."
        || desktop == ".."
        || !desktop
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        bail!("invalid Desktop id {desktop:?}: use 1-64 letters, digits, '-' or '_'");
    }
    Ok(Some(desktop.to_owned()))
}

fn safe_component(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        bail!("empty package name");
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        bail!("package name must use letters, digits, `.`, `_` or `-`");
    }
    Ok(name.to_string())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn component_bytes() -> Vec<u8> {
        wat::parse_str("(component)").unwrap()
    }

    fn command_package(root: &Path, name: &str, module: &[u8]) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("module.wasm"), module).unwrap();
        fs::write(
            package.join("command.toml"),
            format!(
                "schema = 1\n[command]\nname = \"{name}\"\nversion = \"0.1.0\"\nsummary = \"test\"\nmodule = \"module.wasm\"\n"
            ),
        )
        .unwrap();
        package
    }

    fn provider_package(root: &Path, name: &str, module: &[u8]) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(package.join("signatures")).unwrap();
        fs::write(package.join("module.wasm"), module).unwrap();
        fs::write(
            package.join("spore.toml"),
            "schema = 1\n[spore]\nid = \"test.logger\"\nname = \"logger\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"test provider\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n[grants]\n\"soil:logging\" = \"test provider resource\"\n",
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        fs::write(package.join("signatures/test.asc"), b"test signature").unwrap();
        package
    }

    fn options(path: &Path, root: &Path, dev: bool) -> InstallOptions {
        InstallOptions {
            path: path.to_path_buf(),
            root: root.to_path_buf(),
            allow_unsigned_dev: dev,
            provider_roots: Vec::new(),
            composition_cache: None,
            desktop: None,
        }
    }

    #[test]
    fn desktop_bindings_share_generations_and_coexist() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());

        let mut fpl = options(&package, root.path(), true);
        fpl.desktop = Some("fpl".into());
        let first = install(fpl.clone()).unwrap();
        assert_eq!(first.desktop.as_deref(), Some("fpl"));
        assert!(root.path().join("desktops/fpl/hello").is_symlink());
        assert_eq!(
            status_for_desktop(&[root.path().to_path_buf()], "fpl")
                .unwrap()
                .installs
                .len(),
            1
        );
        assert!(
            status_for_desktop(&[root.path().to_path_buf()], "acme")
                .unwrap()
                .installs
                .is_empty()
        );

        fs::write(
            package.join("command.toml"),
            "schema = 1\n[command]\nname = \"hello\"\nversion = \"0.2.0\"\nsummary = \"upgrade canary\"\nmodule = \"module.wasm\"\n",
        )
        .unwrap();
        let second = install(fpl.clone()).unwrap();
        assert_eq!(second.previous.as_deref(), Some(first.generation.as_str()));
        let mut acme = options(&package, root.path(), true);
        acme.desktop = Some("acme".into());
        let acme_install = install(acme.clone()).unwrap();
        assert_eq!(acme_install.desktop.as_deref(), Some("acme"));
        assert!(root.path().join("desktops/acme/hello").is_symlink());

        // One Desktop can roll back to 0.1 while the other stays on 0.2, with
        // both sharing the same immutable generation store.
        let rolled = rollback_scoped(root.path(), &first.id, Some("fpl")).unwrap();
        assert_eq!(rolled.version, "0.1.0");
        assert_eq!(
            status_for_desktop(&[root.path().to_path_buf()], "fpl")
                .unwrap()
                .installs[0]
                .version,
            "0.1.0"
        );
        assert_eq!(
            status_for_desktop(&[root.path().to_path_buf()], "acme")
                .unwrap()
                .installs[0]
                .version,
            "0.2.0"
        );
        assert_eq!(status(root.path()).unwrap().installs.len(), 2);

        let mut invalid = options(&package, root.path(), true);
        invalid.desktop = Some("../fpl".into());
        let error = install(invalid).unwrap_err().to_string();
        assert!(error.contains("invalid Desktop id"), "{error}");

        let mut planned = options(&package, root.path(), true);
        planned.desktop = Some("fpl".into());
        let plan = plan(&planned).unwrap();
        assert_eq!(plan.desktop.as_deref(), Some("fpl"));
        assert_eq!(plan.action, "update");
    }

    #[test]
    fn device_global_and_desktop_bindings_share_the_store_until_unreferenced() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let first = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(first.desktop, None);
        assert!(root.path().join("hello").is_symlink());

        let mut fpl = options(&package, root.path(), true);
        fpl.desktop = Some("fpl".into());
        let bound = install(fpl).unwrap();
        assert_eq!(bound.desktop.as_deref(), Some("fpl"));
        assert_eq!(status(root.path()).unwrap().installs.len(), 2);
        assert_eq!(
            status_for_desktop(&[root.path().to_path_buf()], "fpl")
                .unwrap()
                .installs
                .len(),
            1
        );
        let generations = root.path().join(".loam/generations/hello");
        assert!(generations.is_dir());

        // Removing the Desktop binding leaves the shared generation for the
        // device install; removing the last reference removes the store.
        uninstall_scoped(root.path(), &first.id, Some("fpl")).unwrap();
        assert!(generations.is_dir());
        assert!(
            status_for_desktop(&[root.path().to_path_buf()], "fpl")
                .unwrap()
                .installs
                .is_empty()
        );
        uninstall(root.path(), &first.id).unwrap();
        assert!(!generations.exists());
        assert!(status(root.path()).unwrap().installs.is_empty());
    }

    #[test]
    fn installs_warms_status_and_rolls_back_a_function_command() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let first = install(options(&package, root.path(), true)).unwrap();
        assert!(root.path().join("hello").is_symlink());
        assert!(root.path().join(".warm/hello.json").is_file());
        let status = status(root.path()).unwrap();
        assert_eq!(status.installs[0].current, first.generation);

        fs::write(
            package.join("command.toml"),
            "schema = 1\n[command]\nname = \"hello\"\nversion = \"0.2.0\"\nsummary = \"upgrade canary\"\nmodule = \"module.wasm\"\n",
        )
        .unwrap();
        let second = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(second.previous.as_deref(), Some(first.generation.as_str()));
        let rolled = rollback(root.path(), &first.id).unwrap();
        assert_eq!(rolled.generation, first.generation);
    }

    fn registration_package(root: &Path, version: &str) -> PathBuf {
        let package = root.join("journals");
        fs::create_dir_all(package.join("mcp")).unwrap();
        fs::create_dir_all(package.join("ipc")).unwrap();
        fs::write(package.join("module.wasm"), component_bytes()).unwrap();
        fs::write(package.join("ipc/provider.py"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::write(
            package.join("spore.toml"),
            format!(
                r#"schema = 1
[spore]
id = "dev.test.journals"
name = "journals"
version = "{version}"
license = "MIT"
summary = "registration lifecycle fixture"
[engine]
soil = ">=0.1"
target = "wasm32-wasip2"
[module]
path = "module.wasm"
[launch]
default = "canvas"
surfaces = ["canvas"]
[assets.mcp]
path = "mcp/provider.json"
media_type = "application/json"
[grants]
"soil:journals.control" = "read"
[[actions]]
id = "journals.list"
title = "List"
input = "soil:journals.control/list@0.3.1"
requires = ["soil:journals.control"]
expose = ["mcp"]
idempotent = true
"#
            ),
        )
        .unwrap();
        fs::write(
            package.join("mcp/provider.json"),
            format!(
                r#"{{
  "schema": "mycelium.mcp.provider.v1",
  "id": "journals",
  "version": "{version}",
  "tenant": "fpl",
  "command": "ipc/provider.py",
  "spore": {{"id": "dev.test.journals", "allow_unsigned_dev": true}},
  "operations": [{{"id": "list", "method": "list", "effect": "read"}}],
  "mcp": {{"tools": [{{"name": "journals_list", "operation": "list"}}]}}
}}"#
            ),
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    #[test]
    fn registration_reconciles_across_install_update_rollback_and_uninstall() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = registration_package(source.path(), "0.1.0");
        let first = install(options(&package, root.path(), true)).unwrap();
        let current = status(root.path()).unwrap();
        let receipt = current.installs[0].registration.as_ref().unwrap();
        assert_eq!(receipt.version, "0.1.0");
        assert_eq!(receipt.package_digest, first.package_digest);
        assert_eq!(receipt.generation, first.generation);
        assert_eq!(receipt.actions[0].backing, "provider:journals_list:list");
        assert_eq!(receipt.provider.as_ref().unwrap().id, "journals");

        fs::write(
            package.join("module.wasm"),
            wat::parse_str("(component)").unwrap(),
        )
        .unwrap();
        // change version in both manifest and descriptor
        let manifest = fs::read_to_string(package.join("spore.toml"))
            .unwrap()
            .replace("0.1.0", "0.2.0");
        fs::write(package.join("spore.toml"), manifest).unwrap();
        let provider = fs::read_to_string(package.join("mcp/provider.json"))
            .unwrap()
            .replace("0.1.0", "0.2.0");
        fs::write(package.join("mcp/provider.json"), provider).unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        let second = update(options(&package, root.path(), true)).unwrap();
        let current = status(root.path()).unwrap();
        let receipt = current.installs[0].registration.as_ref().unwrap();
        assert_eq!(receipt.version, "0.2.0");
        assert_eq!(receipt.package_digest, second.package_digest);
        assert_eq!(receipt.generation, second.generation);

        let rolled = rollback(root.path(), "dev.test.journals").unwrap();
        let current = status(root.path()).unwrap();
        let receipt = current.installs[0].registration.as_ref().unwrap();
        assert_eq!(rolled.version, "0.1.0");
        assert_eq!(receipt.version, "0.1.0");
        assert_eq!(receipt.package_digest, first.package_digest);
        assert_eq!(receipt.generation, first.generation);

        let removed = uninstall(root.path(), "dev.test.journals").unwrap();
        assert!(removed.user_data_preserved);
        assert!(status(root.path()).unwrap().installs.is_empty());
    }

    #[test]
    fn registration_failure_does_not_leave_installed_generation() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = registration_package(source.path(), "0.1.0");
        fs::write(
            package.join("mcp/provider.json"),
            r#"{
  "schema": "mycelium.mcp.provider.v1",
  "id": "journals",
  "version": "0.1.0",
  "tenant": "fpl",
  "command": "ipc/provider.py",
  "spore": {"id": "dev.test.journals", "allow_unsigned_dev": true},
  "operations": [],
  "mcp": {"tools": []}
}"#,
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        let error = install(options(&package, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(error.contains("registration failed"), "{error}");
        assert!(status(root.path()).unwrap().installs.is_empty());
        assert!(!root.path().join("journals").exists());
    }

    #[test]
    fn rollback_restores_the_generation_identity_it_activates() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let first = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(first.version, "0.1.0");

        fs::write(
            package.join("command.toml"),
            "schema = 1\n[command]\nname = \"hello\"\nversion = \"0.2.0\"\nsummary = \"upgrade canary\"\nmodule = \"module.wasm\"\n",
        )
        .unwrap();
        let second = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(second.version, "0.2.0");
        assert_ne!(second.package_digest, first.package_digest);

        let rolled = rollback(root.path(), &first.id).unwrap();
        assert_eq!(rolled.generation, first.generation);
        assert_eq!(rolled.previous.as_deref(), Some(second.generation.as_str()));
        assert_eq!(rolled.version, "0.1.0");
        assert_eq!(rolled.package_digest, first.package_digest);

        let status = status(root.path()).unwrap();
        assert_eq!(status.installs[0].current, first.generation);
        assert_eq!(status.installs[0].version, "0.1.0");
        assert_eq!(status.installs[0].package_digest, first.package_digest);
    }

    const FUNCTION_PROVIDER: &str = r#"
        (component
          (core module $m
            (func (export "answer") (result i32) i32.const 42)
          )
          (core instance $i (instantiate $m))
          (func $answer (result u32) (canon lift (core func $i "answer")))
          (instance $api (export "answer" (func $answer)))
          (export "test:echo/echo@0.1.0" (instance $api))
        )
    "#;

    const FUNCTION_CONSUMER: &str = r#"
        (component
          (import "test:echo/echo@0.1.0"
            (instance $api (export "answer" (func (result u32)))))
          (core func $answer (canon lower (func $api "answer")))
          (core module $m
            (import "" "answer" (func $answer (result i32)))
            (func (export "run") (result i32) call $answer)
          )
          (core instance $i
            (instantiate $m (with "" (instance (export "answer" (func $answer))))))
          (func (export "run") (result u32) (canon lift (core func $i "run")))
        )
    "#;

    fn function_provider_package(root: &Path) -> PathBuf {
        let package = root.join("echo-provider");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str(FUNCTION_PROVIDER).unwrap(),
        )
        .unwrap();
        fs::write(
            package.join("spore.toml"),
            "schema = 1\n[spore]\nid = \"test.echo\"\nname = \"echo\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"test provider\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n",
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    const COMPOSABLE_A: &str = r#"
        (component
          (import "soil:records/records@0.1.0" (instance))
          (core module $m
            (func (export "answer") (result i32) i32.const 42))
          (core instance $i (instantiate $m))
          (func $answer (result u32) (canon lift (core func $i "answer")))
          (instance $api (export "answer" (func $answer)))
          (export "fungos:lib/api@0.1.0" (instance $api)))
    "#;

    const COMPOSABLE_B: &str = r#"
        (component
          (import "fungos:lib/api@0.1.0"
            (instance $lib (export "answer" (func $lib_answer (result u32)))))
          (alias export $lib "answer" (func $lib_answer))
          (core func $answer (canon lower (func $lib_answer)))
          (core module $m
            (import "" "answer" (func $answer (result i32)))
            (func (export "run") (result i32) call $answer))
          (core instance $i
            (instantiate $m (with "" (instance (export "answer" (func $answer))))))
          (func $run (result u32) (canon lift (core func $i "run")))
          (instance $api (export "run" (func $run)))
          (instance $cli (export "run" (func $run)))
          (export "fungos:app/run@0.1.0" (instance $api))
          (export "wasi:cli/run@0.2.0" (instance $cli)))
    "#;

    #[allow(clippy::too_many_arguments)]
    fn composable_package(
        root: &Path,
        dir: &str,
        id: &str,
        name: &str,
        version: &str,
        wat: &str,
        grants: &str,
        deps: &str,
    ) -> PathBuf {
        let package = root.join(dir);
        fs::create_dir_all(package.join("signatures")).unwrap();
        fs::write(package.join("module.wasm"), wat::parse_str(wat).unwrap()).unwrap();
        fs::write(
            package.join("spore.toml"),
            format!(
                "schema = 1\n[spore]\nid = \"{id}\"\nname = \"{name}\"\nversion = \"{version}\"\nlicense = \"MIT\"\nsummary = \"composable test package\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n\n[[commands]]\nname = \"{name}\"\nsummary = \"run {name}\"\nmodule = \"module.wasm\"\n[grants]\n{grants}\n[deps]\n{deps}"
            ),
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        fs::write(package.join("signatures/test.asc"), b"test signature").unwrap();
        package
    }

    fn composable_a(root: &Path) -> PathBuf {
        composable_package(
            root,
            "lib-a",
            "fungos.lib",
            "lib",
            "0.1.0",
            COMPOSABLE_A,
            "\"soil:records\" = \"native records import\"\n",
            "",
        )
    }

    fn composable_b(root: &Path, deps: &str, grants: &str) -> PathBuf {
        composable_package(
            root,
            "app-b",
            "fungos.app",
            "app",
            "0.1.0",
            COMPOSABLE_B,
            grants,
            deps,
        )
    }

    fn consumer_command_package(root: &Path, name: &str) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str(FUNCTION_CONSUMER).unwrap(),
        )
        .unwrap();
        fs::write(
            package.join("command.toml"),
            format!("schema = 1\n[command]\nname = \"{name}\"\nversion = \"0.1.0\"\nsummary = \"test consumer\"\nmodule = \"module.wasm\"\n"),
        )
        .unwrap();
        package
    }

    fn dependency_provider_package(root: &Path) -> PathBuf {
        let package = root.join("loam-echo-provider");
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str(FUNCTION_PROVIDER.replace("test:echo", "loam:test")).unwrap(),
        )
        .unwrap();
        fs::write(
            package.join("spore.toml"),
            "schema = 1\n[spore]\nid = \"test.echo\"\nname = \"echo\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"test provider\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n",
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    fn consumer_spore_package(root: &Path, name: &str, provider_version: &str) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(&package).unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str(FUNCTION_CONSUMER.replace("test:echo", "loam:test")).unwrap(),
        )
        .unwrap();
        fs::write(
            package.join("spore.toml"),
            format!(
                "schema = 1\n[spore]\nid = \"test.consumer\"\nname = \"{name}\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"test consumer\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n[deps]\n\"test.echo\" = \"{provider_version}\"\n[grants]\n\"loam:test\" = \"consume echo\"\n[[commands]]\nname = \"{name}\"\nsummary = \"test consumer\"\nmodule = \"module.wasm\"\n"
            ),
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    #[test]
    fn a_dev_install_is_discoverable_without_passing_the_flag_again() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let provider = function_provider_package(source.path());
        install(options(&provider, root.path(), true)).unwrap();
        let registry = PluginRegistry::scan_roots(&[root.path().to_path_buf()]).unwrap();
        assert!(registry.get("test:echo/echo@0.1.0").is_some());
    }

    #[test]
    fn a_provider_version_mismatch_is_reported_as_missing() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let provider = function_provider_package(source.path());
        install(options(&provider, providers.path(), true)).unwrap();
        let consumer = consumer_command_package(source.path(), "echo-consumer");
        let module = consumer.join("module.wasm");
        let mismatched = fs::read_to_string(&module).unwrap();
        fs::write(&module, mismatched.replace("0.1.0", "0.2.0")).unwrap();
        let mut opts = options(&consumer, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let error = install(opts).unwrap_err().to_string();
        assert!(error.contains("test:echo/echo@0.2.0"), "{error}");
    }

    #[test]
    fn a_dependency_is_pinned_and_installed_provider_links() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = composable_a(source.path());
        install(options(&a, providers.path(), true)).unwrap();
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let mut opts = options(&b, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let report = install(opts).unwrap();
        assert_eq!(report.dependencies.len(), 1);
        let pin = &report.dependencies[0];
        assert_eq!(pin.name, "lib");
        assert_eq!(pin.id, "fungos.lib");
        assert_eq!(pin.version, "0.1.0");
        assert!(pin.lock_digest.len() == 64);
        let status = status(root.path()).unwrap();
        assert_eq!(status.installs[0].dependencies, report.dependencies);
        let registry = PluginRegistry::scan_roots(&[providers.path().to_path_buf()]).unwrap();
        assert_eq!(registry.get("fungos:lib/api@0.1.0").unwrap().name, "lib");
    }

    #[test]
    fn a_missing_dependency_is_refused_before_composition() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let error = install(options(&b, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing dependency lib 0.1.0"), "{error}");
    }

    #[test]
    fn an_incompatible_dependency_version_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = composable_package(
            source.path(),
            "lib-a",
            "fungos.lib",
            "lib",
            "0.2.0",
            COMPOSABLE_A,
            "\"soil:records\" = \"native records import\"\n",
            "",
        );
        install(options(&a, providers.path(), true)).unwrap();
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let mut opts = options(&b, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let error = install(opts).unwrap_err().to_string();
        assert!(
            error.contains("requires 0.1.0, installed fungos.lib 0.2.0"),
            "{error}"
        );
    }

    #[test]
    fn an_ambiguous_provider_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = composable_a(source.path());
        install(options(&a, providers.path(), true)).unwrap();
        let second = composable_package(
            source.path(),
            "lib-a-second",
            "fungos.lib.second",
            "lib2",
            "0.1.0",
            COMPOSABLE_A,
            "\"soil:records\" = \"native records import\"\n",
            "",
        );
        install(options(&second, providers.path(), true)).unwrap();
        let registry = PluginRegistry::scan_roots(&[providers.path().to_path_buf()]).unwrap();
        eprintln!(
            "entries={:?} refused={:?}",
            registry
                .entries()
                .map(|e| (&e.id, &e.name, &e.version))
                .collect::<Vec<_>>(),
            registry.refused()
        );
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let mut opts = options(&b, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let error = install(opts).unwrap_err().to_string();
        assert!(error.contains("already provided by"), "{error}");
    }

    #[test]
    fn a_missing_grant_is_refused_before_dependency_resolution() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let b = composable_b(source.path(), "\"lib\" = \"0.1.0\"\n", "");
        let error = install(options(&b, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(error.contains("does not declare"), "{error}");
    }

    #[test]
    fn a_dependency_cycle_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let a = composable_a(source.path());
        install(options(&a, providers.path(), true)).unwrap();
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let mut opts = options(&b, providers.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        install(opts).unwrap();
        // Make the already-installed library depend back on the app. The
        // reinstall sees both installed providers and must refuse the cycle.
        let manifest_path = a.join("spore.toml");
        let mut manifest = fs::read_to_string(&manifest_path).unwrap();
        manifest.push_str("\"app\" = \"0.1.0\"\n");
        fs::write(&manifest_path, manifest).unwrap();
        let loaded = crate::spore::Manifest::load(&a).unwrap();
        let lock = crate::spore::compute_lock(&a, &loaded).unwrap();
        fs::write(a.join("spore.lock"), lock.render()).unwrap();
        let mut opts = options(&a, providers.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let error = install(opts).unwrap_err().to_string();
        assert!(error.contains("dependency cycle"), "{error}");
    }

    #[test]
    fn repeated_dependency_install_is_deterministic() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = composable_a(source.path());
        install(options(&a, providers.path(), true)).unwrap();
        let b = composable_b(
            source.path(),
            "\"lib\" = \"0.1.0\"\n",
            "\"fungos:lib/api\" = \"call the installed library\"\n",
        );
        let mut opts = options(&b, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let first = install(opts.clone()).unwrap();
        let second = install(opts).unwrap();
        assert_eq!(first.package_digest, second.package_digest);
        assert_eq!(first.composition_key, second.composition_key);
        assert_eq!(first.generation, second.generation);
        assert_eq!(first.dependencies, second.dependencies);
    }

    #[test]
    fn installs_a_function_only_provider_and_composes_a_consumer() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let provider = function_provider_package(source.path());
        install(options(&provider, providers.path(), true)).unwrap();
        let consumer = consumer_command_package(source.path(), "echo-consumer");
        let mut opts = options(&consumer, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let report = install(opts).unwrap();
        assert!(report.composition_key.is_some());
        let generation = root
            .path()
            .join(LOAM_DIR)
            .join("generations")
            .join("echo-consumer")
            .join(&report.generation);
        assert!(generation.join("runtime.wasm").is_file());
        assert!(generation.join("runtime.key").is_file());
    }

    #[test]
    fn a_package_dependency_pin_selects_an_exact_provider_and_rejects_mismatch() {
        let source = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let provider = dependency_provider_package(source.path());
        install(options(&provider, providers.path(), true)).unwrap();

        let consumer = consumer_spore_package(source.path(), "dep-consumer", "0.1.0");
        let mut opts = options(&consumer, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        install(opts).unwrap();

        let mismatch = consumer_spore_package(source.path(), "dep-consumer-bad", "0.2.0");
        let mut opts = options(&mismatch, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let error = install(opts).unwrap_err().to_string();
        assert!(error.contains("dependency pin"), "{error}");
    }

    #[test]
    fn status_reads_several_roots() {
        let source = tempfile::tempdir().unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let report = install(options(&package, first.path(), true)).unwrap();
        let status =
            status_roots(&[first.path().to_path_buf(), second.path().to_path_buf()]).unwrap();
        assert_eq!(status.roots.len(), 2);
        assert_eq!(status.installs.len(), 1);
        assert_eq!(status.installs[0].id, report.id);
        assert_eq!(status.installs[0].root, first.path());
    }

    #[test]
    fn a_stale_spore_lock_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = source.path().join("bad");
        fs::create_dir_all(&package).unwrap();
        fs::write(package.join("module.wasm"), b"\0asm").unwrap();
        fs::write(package.join("spore.toml"), "schema = 1\n").unwrap();
        fs::write(package.join("spore.lock"), "bad\n").unwrap();
        assert!(install(options(&package, root.path(), true)).is_err());
    }

    #[test]
    fn an_unsigned_package_needs_dev_mode() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        assert!(install(options(&package, root.path(), false)).is_err());
    }

    fn resource_command(source: &Path, name: &str) -> PathBuf {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/root.wat");
        let source_text = fs::read_to_string(fixture).unwrap().replace(
            "example:service/logging@0.1.0",
            "soil:logging/logging@0.1.0",
        );
        command_package(source, name, &wat::parse_str(source_text).unwrap())
    }

    #[test]
    fn a_missing_provider_is_refused() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = resource_command(source.path(), "needs-provider");
        assert!(install(options(&package, root.path(), true)).is_err());
    }

    #[test]
    fn a_resource_import_is_composed_and_the_source_is_unchanged() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let providers = tempfile::tempdir().unwrap();
        let logger = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/logger.wat");
        provider_package(
            providers.path(),
            "logger",
            &wat::parse_str(fs::read_to_string(logger).unwrap().replace(
                "example:service/logging@0.1.0",
                "soil:logging/logging@0.1.0",
            ))
            .unwrap(),
        );
        let package = resource_command(source.path(), "needs-provider");
        let before = fs::read(package.join("command.toml")).unwrap();
        let mut opts = options(&package, root.path(), true);
        opts.provider_roots = vec![providers.path().to_path_buf()];
        let report = install(opts).unwrap();
        assert!(report.composition_key.is_some());
        let generation = root
            .path()
            .join(LOAM_DIR)
            .join("generations")
            .join("needs-provider")
            .join(&report.generation);
        assert!(generation.join("runtime.wasm").is_file());
        assert!(generation.join("runtime.key").is_file());
        assert!(root.path().join(".warm/needs-provider.json").is_file());
        assert_eq!(fs::read(package.join("command.toml")).unwrap(), before);
        assert!(!package.join("runtime.wasm").exists());
        let registry = command::CommandRegistry::scan(root.path()).unwrap();
        let entry = registry.get("needs-provider").unwrap();
        assert!(entry.runtime_module.is_some());
        assert!(entry.composition_key.is_some());
    }

    #[test]
    fn a_failed_warm_keeps_the_old_symlink() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let first = install(options(&package, root.path(), true)).unwrap();
        let before = fs::read_link(root.path().join("hello")).unwrap();
        fs::write(package.join("module.wasm"), b"not wasm").unwrap();
        assert!(install(options(&package, root.path(), true)).is_err());
        assert_eq!(fs::read_link(root.path().join("hello")).unwrap(), before);
        assert_eq!(
            status(root.path()).unwrap().installs[0].current,
            first.generation
        );
    }

    #[test]
    fn install_copies_the_source_instead_of_writing_it() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let before = fs::read(package.join("command.toml")).unwrap();
        install(options(&package, root.path(), true)).unwrap();
        assert_eq!(fs::read(package.join("command.toml")).unwrap(), before);
        assert!(!package.join("runtime.wasm").exists());
    }

    #[test]
    fn status_is_empty_for_a_new_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(status(root.path()).unwrap().installs.is_empty());
    }

    #[test]
    fn package_digest_is_stable_and_changes_with_content() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        command_package(one.path(), "hello", &component_bytes());
        command_package(two.path(), "hello", &component_bytes());
        let a = package_digest(&one.path().join("hello")).unwrap();
        let b = package_digest(&two.path().join("hello")).unwrap();
        assert_eq!(a, b);
        let file = one.path().join("hello/module.wasm");
        let mut bytes = fs::read(&file).unwrap();
        bytes.extend_from_slice(b"x");
        fs::write(file, bytes).unwrap();
        assert_ne!(a, package_digest(&one.path().join("hello")).unwrap());
    }

    #[test]
    fn source_read_is_not_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let package = command_package(dir.path(), "hello", &component_bytes());
        let mut file = File::open(package.join("command.toml")).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert!(text.contains("hello"));
    }
    const HEALTH_PROBE: &str = r#"
        (component
          (core module $m
            (func (export "probe") (result i32) i32.const 7)
          )
          (core instance $i (instantiate $m))
          (func (export "probe") (result u32) (canon lift (core func $i "probe")))
        )
    "#;

    fn health_package(source: &Path, dir: &str, version: &str, healthy: bool) -> PathBuf {
        let package = source.join(dir);
        fs::create_dir_all(&package).unwrap();
        let module = if healthy {
            wat::parse_str(HEALTH_PROBE).unwrap()
        } else {
            component_bytes()
        };
        fs::write(package.join("module.wasm"), module).unwrap();
        fs::write(
            package.join("spore.toml"),
            format!(
                "schema = 1\n[spore]\nid = \"test.health\"\nname = \"health\"\nversion = \"{version}\"\nlicense = \"MIT\"\nsummary = \"health qualification fixture\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"native\"\nsurfaces = [\"native\"]\n[grants]\n\"loam:image\" = \"health probe\"\n"
            ),
        )
        .unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    #[test]
    fn idempotent_reinstall_preserves_the_previous_generation() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let first = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(first.version, "0.1.0");

        fs::write(
            package.join("command.toml"),
            "schema = 1\n[command]\nname = \"hello\"\nversion = \"0.2.0\"\nsummary = \"upgrade canary\"\nmodule = \"module.wasm\"\n",
        )
        .unwrap();
        let second = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(second.version, "0.2.0");
        assert_eq!(second.previous.as_deref(), Some(first.generation.as_str()));

        let again = install(options(&package, root.path(), true)).unwrap();
        assert_eq!(again.generation, second.generation);
        assert_eq!(again.previous.as_deref(), Some(first.generation.as_str()));
        let current = status(root.path()).unwrap();
        assert_eq!(
            current.installs[0].previous.as_deref(),
            Some(first.generation.as_str())
        );

        let rolled = rollback(root.path(), &first.id).unwrap();
        assert_eq!(rolled.version, "0.1.0");
        assert_eq!(rolled.generation, first.generation);
        assert_eq!(rolled.package_digest, first.package_digest);
    }

    #[test]
    fn abandoned_owned_staging_is_cleaned_only_with_a_matching_txn_marker() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let staging = root.path().join(LOAM_DIR).join("staging");
        let owned = staging.join("owned-abandoned");
        fs::create_dir_all(owned.join("pkg")).unwrap();
        fs::write(owned.join("pkg/partial"), b"partial").unwrap();
        fs::write(
            owned.join(TXN_MARKER),
            format!(
                "schema={TXN_SCHEMA}\nroot={}\npid=999999\nstarted_at_ms=1\n",
                root.path().canonicalize().unwrap().display()
            ),
        )
        .unwrap();
        let foreign = staging.join("foreign-do-not-touch");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("keep.txt"), b"keep").unwrap();
        let other_root = staging.join("other-root-owned");
        fs::create_dir_all(&other_root).unwrap();
        fs::write(
            other_root.join(TXN_MARKER),
            format!("schema={TXN_SCHEMA}\nroot=/some/other/root\npid=999999\nstarted_at_ms=1\n"),
        )
        .unwrap();

        install(options(&package, root.path(), true)).unwrap();
        assert!(!owned.exists(), "owned abandoned staging should be cleaned");
        assert_eq!(fs::read(foreign.join("keep.txt")).unwrap(), b"keep");
        assert!(
            other_root.exists(),
            "staging for a different root must be preserved"
        );
    }

    #[test]
    fn concurrent_install_is_refused_while_the_root_lock_is_held() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let lock = acquire_root_lock(root.path()).unwrap();
        let error = install(options(&package, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("another loam transaction is already running")
                || error.contains("install already in progress"),
            "{error}"
        );
        drop(lock);
        install(options(&package, root.path(), true)).unwrap();
    }

    #[test]
    fn failed_health_activation_rolls_back_to_known_good_and_preserves_data() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("user-data.txt");
        fs::write(&data, b"synthetic user data").unwrap();

        let a = health_package(source.path(), "health-a", "0.1.0", true);
        let first = install(options(&a, root.path(), true)).unwrap();
        let b = health_package(source.path(), "health-b", "0.2.0", true);
        let second = install(options(&b, root.path(), true)).unwrap();
        assert_eq!(second.previous.as_deref(), Some(first.generation.as_str()));

        let c = health_package(source.path(), "health-c", "0.3.0", false);
        let error = install(options(&c, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(error.contains("health"), "{error}");
        let after = status(root.path()).unwrap();
        assert_eq!(after.installs[0].version, "0.2.0");
        assert_eq!(after.installs[0].current, second.generation);
        assert_eq!(
            after.installs[0].previous.as_deref(),
            Some(first.generation.as_str())
        );
        let link = fs::read_link(root.path().join("health")).unwrap();
        assert!(link.ends_with(&second.generation));
        assert_eq!(fs::read(&data).unwrap(), b"synthetic user data");

        let rolled = rollback(root.path(), "test.health").unwrap();
        assert_eq!(rolled.version, "0.1.0");
        assert_eq!(rolled.generation, first.generation);
        assert_eq!(fs::read(&data).unwrap(), b"synthetic user data");
    }

    #[test]
    fn plan_is_typed_read_only_and_update_requires_existing_install() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let a = health_package(source.path(), "plan-a", "0.1.0", true);
        let b = health_package(source.path(), "plan-b", "0.2.0", true);
        let plan_a = plan(&options(&a, root.path(), true)).unwrap();
        assert_eq!(plan_a.action, "install");
        assert!(!root.path().join(LOAM_DIR).join(STATE_FILE).exists());
        let error = update(options(&b, root.path(), true))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not installed"), "{error}");
        install(options(&a, root.path(), true)).unwrap();
        let plan_b = plan(&options(&b, root.path(), true)).unwrap();
        assert_eq!(plan_b.action, "update");
        assert_eq!(plan_b.current_version.as_deref(), Some("0.1.0"));
        assert_eq!(plan_b.health, "image-probe");
        let updated = update(options(&b, root.path(), true)).unwrap();
        assert_eq!(updated.version, "0.2.0");
        assert_eq!(status(root.path()).unwrap().installs[0].version, "0.2.0");
    }

    #[test]
    fn uninstall_preserves_user_data_and_refuses_unmanaged_real_directories() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        let report = install(options(&package, root.path(), true)).unwrap();
        let data = root.path().join("user-data.txt");
        fs::write(&data, b"keep me").unwrap();
        let removed = uninstall(root.path(), &report.id).unwrap();
        assert_eq!(removed.id, report.id);
        assert!(removed.removed_link);
        assert!(!root.path().join("hello").exists());
        assert!(
            !root
                .path()
                .join(LOAM_DIR)
                .join("generations")
                .join("hello")
                .exists()
        );
        assert_eq!(fs::read(&data).unwrap(), b"keep me");
        assert!(status(root.path()).unwrap().installs.is_empty());

        let unmanaged = root.path().join("real-package");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("keep.txt"), b"do not delete").unwrap();
        let error = uninstall(root.path(), "real-package")
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown install"), "{error}");
        assert_eq!(
            fs::read(unmanaged.join("keep.txt")).unwrap(),
            b"do not delete"
        );

        let report = install(options(&package, root.path(), true)).unwrap();
        fs::remove_file(root.path().join("hello")).unwrap();
        fs::create_dir_all(root.path().join("hello")).unwrap();
        fs::write(root.path().join("hello/keep.txt"), b"real").unwrap();
        let error = uninstall(root.path(), &report.id).unwrap_err().to_string();
        assert!(
            error.contains("real directory") || error.contains("unmanaged"),
            "{error}"
        );
        assert_eq!(
            fs::read(root.path().join("hello/keep.txt")).unwrap(),
            b"real"
        );
    }
    #[test]
    fn doctor_and_repair_restore_previous_known_good_and_preserve_unmanaged_data() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("user-data.txt");
        fs::write(&data, b"keep user data").unwrap();
        let unmanaged = root.path().join("real-package");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("keep.txt"), b"keep unmanaged").unwrap();

        let a = health_package(source.path(), "health-a", "0.1.0", true);
        let first = install(options(&a, root.path(), true)).unwrap();
        let b = health_package(source.path(), "health-b", "0.2.0", true);
        let second = install(options(&b, root.path(), true)).unwrap();
        let corrupt = generation_dir(root.path(), "health", &second.generation);
        fs::write(corrupt.join("module.wasm"), b"not wasm").unwrap();

        let report = doctor(root.path(), None, None).unwrap();
        assert!(!report.ok, "{report:?}");
        assert!(
            report.issues.iter().any(|issue| {
                matches!(issue.kind.as_str(), "corrupt_payload" | "digest_mismatch")
            }),
            "{report:?}"
        );
        assert!(
            !report
                .issues
                .iter()
                .any(|issue| issue.id.as_deref() == Some("real-package")),
            "unmanaged directories must not be treated as corrupt installs: {report:?}"
        );

        let repaired = repair(root.path(), None, None).unwrap();
        assert!(repaired.ok, "{repaired:?}");
        assert!(
            repaired.repaired.iter().any(|known| {
                known.generation == first.generation
                    && known.version == "0.1.0"
                    && known.package_digest == first.package_digest
            }),
            "{repaired:?}"
        );
        let receipt = repaired.receipt.expect("repair writes a receipt");
        assert!(receipt.is_file());
        let receipt_text = fs::read_to_string(&receipt).unwrap();
        assert!(receipt_text.contains(&first.generation));
        assert!(!receipt_text.contains("keep user data"));
        let after = status(root.path()).unwrap();
        assert_eq!(after.installs[0].current, first.generation);
        assert_eq!(after.installs[0].version, "0.1.0");
        assert_eq!(after.installs[0].package_digest, first.package_digest);
        assert!(
            fs::read_link(root.path().join("health"))
                .unwrap()
                .ends_with(&first.generation)
        );
        assert_eq!(fs::read(&data).unwrap(), b"keep user data");
        assert_eq!(
            fs::read(unmanaged.join("keep.txt")).unwrap(),
            b"keep unmanaged"
        );
        let clean = doctor(root.path(), None, None).unwrap();
        assert!(clean.ok, "{clean:?}");
    }

    #[test]
    fn doctor_and_repair_clean_owned_staging_and_remove_in_root_stale_socket() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let package = command_package(source.path(), "hello", &component_bytes());
        install(options(&package, root.path(), true)).unwrap();
        let staging = root.path().join(LOAM_DIR).join("staging");
        let owned = staging.join("owned-abandoned");
        fs::create_dir_all(&owned).unwrap();
        fs::write(
            owned.join(TXN_MARKER),
            format!(
                "schema={TXN_SCHEMA}\nroot={}\npid=999999\nstarted_at_ms=1\n",
                root.path().canonicalize().unwrap().display()
            ),
        )
        .unwrap();
        let foreign = staging.join("foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("keep.txt"), b"keep").unwrap();
        let socket = root.path().join("stale.sock");
        {
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            drop(listener);
        }
        assert!(socket.exists());

        let report = doctor(root.path(), None, Some(&socket)).unwrap();
        assert!(report.stale_socket);
        assert!(
            report
                .abandoned_staging
                .iter()
                .any(|path| path.contains("owned-abandoned"))
        );
        let repaired = repair(root.path(), None, Some(&socket)).unwrap();
        assert!(repaired.ok, "{repaired:?}");
        assert!(!owned.exists());
        assert_eq!(fs::read(foreign.join("keep.txt")).unwrap(), b"keep");
        assert!(
            !socket.exists(),
            "in-root stale socket is removed by repair"
        );
        assert!(repaired.receipt.is_some());
    }

    #[test]
    fn doctor_does_not_equate_unmanaged_or_remote_only_with_corrupt_install() {
        let root = tempfile::tempdir().unwrap();
        let unmanaged = root.path().join("store");
        fs::create_dir_all(&unmanaged).unwrap();
        fs::write(unmanaged.join("keep.txt"), b"remote-less local dir").unwrap();
        let report = doctor(root.path(), None, None).unwrap();
        assert!(report.ok, "{report:?}");
        assert!(report.issues.is_empty(), "{report:?}");
        let repaired = repair(root.path(), None, None).unwrap();
        assert!(repaired.ok, "{repaired:?}");
        assert_eq!(
            fs::read(unmanaged.join("keep.txt")).unwrap(),
            b"remote-less local dir"
        );
    }

    #[test]
    fn doctor_detects_failed_health_and_repair_restores_known_good() {
        let source = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("user-data.txt");
        fs::write(&data, b"health repair data").unwrap();
        let a = health_package(source.path(), "health-a", "0.1.0", true);
        let first = install(options(&a, root.path(), true)).unwrap();

        let bad = health_package(source.path(), "health-c", "0.2.0", false);
        let manifest = crate::spore::Manifest::load(&bad).unwrap();
        let (_, bad_version, bad_digest, package_dir) =
            identity(&bad, Some(&manifest), &[]).unwrap();
        let bad_generation = generation_key(&bad_digest, None);
        let dest = generation_dir(root.path(), &package_dir, &bad_generation);
        fs::create_dir_all(&dest).unwrap();
        for name in ["module.wasm", "spore.toml", "spore.lock"] {
            fs::copy(bad.join(name), dest.join(name)).unwrap();
        }
        let mut state = load_state(root.path()).unwrap();
        let mut record = state.installs.get("test.health").unwrap().clone();
        record.version = bad_version;
        record.package_digest = bad_digest;
        record.current = bad_generation.clone();
        record.previous = Some(first.generation.clone());
        state.installs.insert("test.health".into(), record);
        save_state(root.path(), &state).unwrap();
        activate(root.path(), &package_dir, &bad_generation, None).unwrap();

        let report = doctor(root.path(), None, None).unwrap();
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == "health_failed"),
            "{report:?}"
        );
        let repaired = repair(root.path(), None, None).unwrap();
        assert!(repaired.ok, "{repaired:?}");
        let after = status(root.path()).unwrap();
        assert_eq!(after.installs[0].version, "0.1.0");
        assert_eq!(after.installs[0].current, first.generation);
        assert_eq!(fs::read(&data).unwrap(), b"health repair data");
    }
    #[test]
    fn repair_handles_missing_payload_and_digest_mismatch_to_previous_known_good() {
        for (label, mutate) in [("missing", "missing" as &str), ("digest", "digest")] {
            let source = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let marker = root.path().join("user-data.txt");
            fs::write(&marker, format!("data-{label}")).unwrap();
            let a = health_package(source.path(), "health-a", "0.1.0", true);
            let first = install(options(&a, root.path(), true)).unwrap();
            let b = health_package(source.path(), "health-b", "0.2.0", true);
            let second = install(options(&b, root.path(), true)).unwrap();
            let generation_path = generation_dir(root.path(), "health", &second.generation);
            if mutate == "missing" {
                fs::remove_dir_all(&generation_path).unwrap();
            } else {
                let lock = fs::read_to_string(generation_path.join("spore.lock")).unwrap();
                let corrupt = lock
                    .lines()
                    .map(|line| {
                        if line.starts_with("digest ") {
                            "digest 0000000000000000000000000000000000000000000000000000000000000000"
                        } else {
                            line
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    + "\n";
                fs::write(generation_path.join("spore.lock"), corrupt).unwrap();
            }
            let report = doctor(root.path(), None, None).unwrap();
            let expected = if mutate == "missing" {
                "missing_payload"
            } else {
                "digest_mismatch"
            };
            assert!(
                report.issues.iter().any(|issue| issue.kind == expected),
                "{label}: {report:?}"
            );
            let repaired = repair(root.path(), None, None).unwrap();
            assert!(repaired.ok, "{label}: {repaired:?}");
            assert_eq!(
                repaired.repaired[0].generation, first.generation,
                "{label}: {:?}",
                repaired.repaired
            );
            assert_eq!(repaired.repaired[0].version, "0.1.0");
            assert_eq!(repaired.repaired[0].package_digest, first.package_digest);
            let after = status(root.path()).unwrap();
            assert_eq!(after.installs[0].version, "0.1.0");
            assert_eq!(after.installs[0].package_digest, first.package_digest);
            assert_eq!(
                fs::read(&marker).unwrap(),
                format!("data-{label}").as_bytes()
            );
        }
    }
}

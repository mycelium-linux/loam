//! Installed Spore exports and the linker that satisfies guest imports.
//!
//! A plugin is not a second package format. It is a Spore that exports one or
//! more capability interfaces instead of only consuming them. The registry
//! indexes those exports; the linker instantiates the provider and satisfies
//! the consumer's import.
//!
//! Linking is not granting. A provider's exports say what it offers. The
//! consumer still needs the same interface in its own `requires`/`[grants]`,
//! and the provider's own imports are checked against its own manifest.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use wasm_compose::{
    composer::ComponentComposer,
    config::{Config, Dependency, Instantiation, InstantiationArg},
};
use wasmtime::{
    Engine, Store,
    component::{
        Component, Instance, Linker,
        types::{ComponentInstance, ComponentItem},
    },
};

/// Where an installed Spore's module lives and what it exports.
#[derive(Debug, Clone, Serialize)]
pub struct PluginEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub package: PathBuf,
    pub module: PathBuf,
    pub provides: Vec<String>,
    pub requires: Vec<String>,
    /// Exact WIT/provider dependency pins declared by this package.
    #[serde(default)]
    pub deps: std::collections::BTreeMap<String, String>,
    /// The declared sidecar command, if this is a native-sidecar plugin.
    pub native: Option<String>,
    /// Resolved local sidecar path. `None` for a wasm-only plugin or a bare
    /// program name resolved on PATH.
    pub sidecar_path: Option<PathBuf>,
    pub lock_digest: String,
    pub signed: bool,
    pub dev: bool,
}

/// Exports found on one Spore that could not be indexed, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginRefusal {
    pub name: String,
    pub reason: String,
}

/// Installed providers, keyed by canonical WIT interface name.
#[derive(Debug, Clone)]
pub struct PluginRegistry {
    roots: Vec<PathBuf>,
    plugins: BTreeMap<String, PluginEntry>,
    refused: Vec<PluginRefusal>,
    allow_unsigned_dev: bool,
}

impl PluginRegistry {
    pub fn empty() -> Self {
        Self {
            roots: Vec::new(),
            plugins: BTreeMap::new(),
            refused: Vec::new(),
            allow_unsigned_dev: false,
        }
    }

    /// Build a registry from an already-resolved plan.
    ///
    /// This is how a live image uses exactly the providers its `ImageHostPlan`
    /// selected, instead of rescanning roots and possibly choosing a different
    /// version at start.
    pub fn from_entries(entries: Vec<PluginEntry>) -> Self {
        let mut registry = Self::empty();
        for entry in entries {
            registry.offer(entry);
        }
        registry
    }

    /// Scan roots in order. The first package to claim an interface wins; a
    /// later claim is refused rather than silently shadowing it.
    pub fn scan_roots(roots: &[PathBuf]) -> Result<Self> {
        Self::scan_roots_with(roots, false)
    }

    /// Scan roots, allowing an unsigned package only when the caller explicitly
    /// asked for a development install.
    pub fn scan_roots_dev(roots: &[PathBuf], allow_unsigned_dev: bool) -> Result<Self> {
        Self::scan_roots_with(roots, allow_unsigned_dev)
    }

    fn scan_roots_with(roots: &[PathBuf], allow_unsigned_dev: bool) -> Result<Self> {
        let mut registry = Self {
            roots: roots.to_vec(),
            plugins: BTreeMap::new(),
            refused: Vec::new(),
            allow_unsigned_dev,
        };
        for root in roots {
            let dev_packages = crate::install::dev_packages(root)?;
            let directory = match std::fs::read_dir(root) {
                Ok(directory) => directory,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(anyhow::Error::new(error)
                        .context(format!("read plugin root {}", root.display())));
                }
            };
            let mut packages = Vec::new();
            for entry in directory {
                let entry =
                    entry.with_context(|| format!("read plugin root {}", root.display()))?;
                if entry.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                let package = entry.path();
                if package.is_dir() {
                    packages.push(package);
                }
            }
            packages.sort();
            for package in packages {
                let name = package
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                registry.collect(&package, dev_packages.contains(&name));
            }
        }
        Ok(registry)
    }

    /// Scan the same roots a shell uses: hand-installed commands first, then
    /// Spores installed by a store.
    pub fn scan_default() -> Result<Self> {
        Self::scan_default_dev(false)
    }

    pub fn scan_default_dev(allow_unsigned_dev: bool) -> Result<Self> {
        let command_root = std::env::var_os("FUNGOS_COMMAND_ROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_default()
                    .join(".local/share/fungos/commands")
            });
        Self::scan_roots_dev(&super::roots(command_root), allow_unsigned_dev)
    }

    fn collect(&mut self, package: &Path, installed_dev: bool) {
        match inspect_package(package, self.allow_unsigned_dev || installed_dev) {
            Ok(Some(entry)) => self.offer(entry),
            Ok(None) => {}
            Err(error) => self.refuse(package, format!("{error:#}")),
        }
    }

    fn offer(&mut self, entry: PluginEntry) {
        for interface in &entry.provides {
            if let Some(existing) = self.plugins.get(interface) {
                self.refuse(
                    &entry.package,
                    format!(
                        "{interface} is already provided by {}",
                        existing.package.display()
                    ),
                );
                return;
            }
        }
        for interface in &entry.provides {
            self.plugins.insert(interface.clone(), entry.clone());
        }
    }

    fn refuse(&mut self, package: &Path, reason: String) {
        let name = package.file_name().map_or_else(
            || package.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        self.refused.push(PluginRefusal { name, reason });
    }

    /// Find a provider by package id or by one of its interfaces.
    pub fn inspect(&self, target: &str) -> Vec<&PluginEntry> {
        self.plugins
            .values()
            .filter(|entry| entry.id == target || entry.provides.iter().any(|i| i == target))
            .collect()
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn entries(&self) -> impl Iterator<Item = &PluginEntry> {
        self.plugins.values()
    }

    pub fn get(&self, interface: &str) -> Option<&PluginEntry> {
        self.plugins.get(interface)
    }

    /// Resolve a provider by its canonical interface and enforce the consumer's
    /// exact package/version pins. An empty pin map preserves the old exact
    /// interface resolution. A pin that names the selected provider's id must
    /// match its package version; a mismatch is incompatible, not a fallback.
    pub fn resolve(
        &self,
        interface: &str,
        deps: &std::collections::BTreeMap<String, String>,
    ) -> Result<Option<&PluginEntry>> {
        let Some(entry) = self.get(interface) else {
            return Ok(None);
        };
        if let Some(expected) = deps.get(&entry.id)
            && expected != &entry.version
        {
            bail!(
                "provider {} version {} does not satisfy dependency pin {} = {}",
                entry.id,
                entry.version,
                entry.id,
                expected
            );
        }
        Ok(Some(entry))
    }

    pub fn interfaces(&self) -> impl Iterator<Item = (&str, &PluginEntry)> {
        self.plugins
            .iter()
            .map(|(interface, entry)| (interface.as_str(), entry))
    }

    pub fn refused(&self) -> &[PluginRefusal] {
        &self.refused
    }

    /// The sidecar command for the first provider this guest imports, if any.
    ///
    /// A wasm-only plugin has no sidecar. A provider with `launch.native` gets
    /// one process per command run; a relative name is resolved inside the
    /// package first, then on PATH.
    pub fn native_for(
        &self,
        engine: &Engine,
        guest: &Component,
    ) -> Option<(String, Option<PathBuf>)> {
        let mut seen = std::collections::BTreeSet::new();
        for (import, _) in guest.component_type().imports(engine) {
            let Some(entry) = self.plugins.get(import) else {
                continue;
            };
            if !seen.insert(entry.module.clone()) {
                continue;
            }
            let Some(program) = entry.native.as_deref() else {
                continue;
            };
            let path = Path::new(program);
            let local = entry.package.join(path);
            if path.is_absolute() || local.is_file() {
                return Some((local.display().to_string(), Some(entry.package.clone())));
            }
            return Some((program.to_string(), Some(entry.package.clone())));
        }
        None
    }

    /// Instantiate every provider this guest imports and link its exported
    /// instance into the guest's linker.
    ///
    /// Providers are deduplicated by package, so a Spore exporting three
    /// interfaces is instantiated once. The plugin instance and the guest share
    /// the store; a plugin gets exactly the imports its own linker already
    /// offered.
    pub fn link<T>(
        &self,
        engine: &Engine,
        linker: &mut Linker<T>,
        store: &mut Store<T>,
        guest: &Component,
    ) -> Result<Vec<String>>
    where
        T: 'static,
    {
        self.link_inner(engine, linker, store, guest, None)
    }

    /// Link only the provider interfaces covered by the caller's grants.
    ///
    /// An empty grant set links no provider. This is the enforcement point for
    /// an image host: a provider that is installed but not granted never enters
    /// the linker, so the guest sees a missing binding rather than a broad
    /// host-call table.
    pub fn link_allowed<T>(
        &self,
        engine: &Engine,
        linker: &mut Linker<T>,
        store: &mut Store<T>,
        guest: &Component,
        allowed: &[String],
    ) -> Result<Vec<String>>
    where
        T: 'static,
    {
        self.link_inner(engine, linker, store, guest, Some(allowed))
    }

    fn link_inner<T>(
        &self,
        engine: &Engine,
        linker: &mut Linker<T>,
        store: &mut Store<T>,
        guest: &Component,
        allowed: Option<&[String]>,
    ) -> Result<Vec<String>>
    where
        T: 'static,
    {
        let mut linked = Vec::new();
        let mut instances: BTreeMap<PathBuf, Instance> = BTreeMap::new();
        for (import, _) in guest.component_type().imports(engine) {
            let Some(entry) = self.plugins.get(import) else {
                continue;
            };
            if let Some(allowed) = allowed
                && !allowed.iter().any(|grant| grant_covers(grant, import))
            {
                continue;
            }
            let instance = match instances.get(&entry.module) {
                Some(instance) => *instance,
                None => {
                    let component =
                        Component::from_file(engine, &entry.module).map_err(|error| {
                            anyhow::anyhow!("compile plugin {}: {error}", entry.module.display())
                        })?;
                    let instance =
                        linker
                            .instantiate(&mut *store, &component)
                            .map_err(|error| {
                                anyhow::anyhow!(
                                    "instantiate plugin {}: {error}",
                                    entry.package.display()
                                )
                            })?;
                    instances.insert(entry.module.clone(), instance);
                    instance
                }
            };
            link_export_instance(engine, linker, store, instance, import)?;
            linked.push(import.to_string());
        }
        Ok(linked)
    }
}

/// Check one directory as a plugin package.
///
/// `Ok(None)` means the directory is a ordinary Spore (or command) with no
/// non-WASI export, not a broken plugin. `Err` is the reason a package that
/// claims to be a plugin is not usable.
pub fn inspect_package(package: &Path, allow_unsigned_dev: bool) -> Result<Option<PluginEntry>> {
    let manifest_path = package.join("spore.toml");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let manifest = crate::spore::Manifest::load(package)?;
    let Some(module) = &manifest.module else {
        return Ok(None);
    };
    let module_path = package.join(&module.path);
    let bytes = std::fs::read(&module_path)
        .with_context(|| format!("read module {}", module_path.display()))?;
    let exports = crate::spore::exported_interfaces(&bytes)?;
    // A command exports `wasi:cli/run`; an HTTP service exports
    // `wasi:http/incoming-handler`. Those are faces, not plugin capabilities.
    let provides: Vec<String> = exports
        .into_iter()
        .filter(|interface| !interface.starts_with("wasi:"))
        .collect();
    if provides.is_empty() {
        return Ok(None);
    }

    let lock_path = package.join(crate::spore::LOCK_NAME);
    if !lock_path.is_file() {
        bail!("plugin Spore has no spore.lock");
    }
    let lock = crate::spore::check(package)
        .map_err(|error| anyhow::anyhow!("plugin Spore is not sealed: {error}"))?;
    let signed = has_signature(package);
    if !signed && !allow_unsigned_dev {
        bail!("plugin Spore has no signatures/*.asc; pass --allow-unsigned-dev");
    }

    let imported = crate::spore::imported_interfaces(&bytes)?;
    let sidecar = manifest
        .plugin
        .as_ref()
        .and_then(|plugin| plugin.sidecar.clone());
    let mut sidecar_path = None;
    if let Some(sidecar) = &sidecar {
        let is_package_path =
            Path::new(sidecar).components().count() > 1 || sidecar.starts_with('.');
        if is_package_path {
            let local = package.join(sidecar);
            if !local.is_file() {
                bail!("declared sidecar {sidecar} is missing from the package");
            }
            if !executable(&local) {
                bail!("declared sidecar {sidecar} is not executable");
            }
            let normalized = sidecar.trim_start_matches("./").replace('\\', "/");
            if !lock.files.iter().any(|file| file.path == normalized) {
                bail!("declared sidecar {sidecar} is not covered by spore.lock");
            }
            sidecar_path = Some(local);
        } else {
            let Some(found) = resolve_program(sidecar) else {
                bail!("declared sidecar {sidecar} was not found on PATH");
            };
            if !executable(&found) {
                bail!("declared sidecar {sidecar} is not executable");
            }
            sidecar_path = Some(found);
        }
        if !imported
            .iter()
            .any(|interface| interface == "loam:plugin/ipc@0.1.0")
        {
            bail!("a native-sidecar plugin must import loam:plugin/ipc@0.1.0");
        }
    }

    Ok(Some(PluginEntry {
        id: manifest.spore.id.clone(),
        name: manifest.spore.name.clone(),
        version: manifest.spore.version.clone(),
        package: package.to_path_buf(),
        module: module_path,
        provides,
        requires: manifest.grants.keys().cloned().collect(),
        deps: manifest.deps.clone(),
        native: sidecar,
        sidecar_path,
        lock_digest: lock.digest,
        signed,
        dev: !signed,
    }))
}

fn executable(path: &Path) -> bool {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return false,
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_program(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let path = Path::new(program);
        return path.is_file().then(|| path.to_path_buf());
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn grant_covers(grant: &str, import: &str) -> bool {
    grant == import
        || import.strip_prefix(grant).is_some_and(|rest| {
            rest.starts_with('/') || rest.starts_with('@') || rest.starts_with('.')
        })
}

/// Stable cache key for one provider/consumer/import composition.
pub fn composition_key(root: &Path, provider: &Path, import: &str) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"loam-composition-v1 ");
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    hasher.update(b" ");
    hasher.update(import.as_bytes());
    hasher.update(b" ");
    hasher.update(std::fs::read(root).with_context(|| format!("read {}", root.display()))?);
    hasher.update(b" ");
    hasher.update(std::fs::read(provider).with_context(|| format!("read {}", provider.display()))?);
    Ok(format!("{:x}", hasher.finalize()))
}

/// Compose into a digest-keyed cache, then copy the cached bytes to `out`.
///
/// Returns `true` when the cache already held the composition.
pub fn compose_cached(
    root: &Path,
    provider: &Path,
    import: &str,
    cache_dir: &Path,
    out: &Path,
) -> Result<bool> {
    std::fs::create_dir_all(cache_dir)
        .with_context(|| format!("create composition cache {}", cache_dir.display()))?;
    let key = composition_key(root, provider, import)?;
    let cached = cache_dir.join(format!("{key}.wasm"));
    let hit = cached.is_file();
    if !hit {
        let temp = tempfile::NamedTempFile::new_in(cache_dir)
            .with_context(|| format!("create composition temp in {}", cache_dir.display()))?;
        compose_provider(root, provider, import, temp.path())?;
        temp.persist(&cached).map_err(|error| {
            anyhow::anyhow!("install composition cache {}: {error}", cached.display())
        })?;
    }
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(&cached, out)
        .with_context(|| format!("copy composition {} to {}", cached.display(), out.display()))?;
    Ok(hit)
}

/// Default cache location for compiled compositions.
///
/// `LOAM_COMPOSE_CACHE` overrides it. Otherwise use the user cache dir on Unix,
/// with a stable fallback for hosts that do not set XDG_CACHE_HOME.
pub fn default_composition_cache() -> PathBuf {
    if let Some(path) = std::env::var_os("LOAM_COMPOSE_CACHE") {
        return PathBuf::from(path);
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".cache/loam/compose");
    }
    std::env::temp_dir().join("loam-compose")
}

/// Compose one provider component into a root component at install/build time.
///
/// `import` is the canonical WIT instance import the provider satisfies.
pub fn compose_provider(root: &Path, provider: &Path, import: &str, out: &Path) -> Result<()> {
    let dir = root.parent().unwrap_or_else(|| Path::new("."));
    let mut config = Config {
        dir: dir.to_path_buf(),
        ..Config::default()
    };
    let name = "logger";
    config.dependencies.insert(
        name.to_string(),
        Dependency {
            path: provider.to_path_buf(),
        },
    );
    let mut instantiation = Instantiation {
        dependency: Some(name.to_string()),
        ..Instantiation::default()
    };
    instantiation.arguments.insert(
        import.to_string(),
        InstantiationArg {
            instance: name.to_string(),
            export: Some(import.to_string()),
        },
    );
    config
        .instantiations
        .insert("root".to_string(), instantiation);
    let bytes = ComponentComposer::new(root, &config).compose()?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out, bytes)?;
    Ok(())
}

fn has_signature(package: &Path) -> bool {
    let Ok(directory) = std::fs::read_dir(package.join("signatures")) else {
        return false;
    };
    directory.flatten().any(|entry| {
        entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "asc")
    })
}

fn link_export_instance<T>(
    engine: &Engine,
    linker: &mut Linker<T>,
    store: &mut Store<T>,
    instance: Instance,
    name: &str,
) -> Result<()>
where
    T: 'static,
{
    let component = instance
        .get_export(&mut *store, None, name)
        .ok_or_else(|| anyhow::anyhow!("plugin does not export {name}"))?;
    let ComponentItem::ComponentInstance(exports) = component.0 else {
        bail!("plugin export {name} is not an instance");
    };
    let instance_index = instance
        .get_export_index(&mut *store, None, name)
        .ok_or_else(|| anyhow::anyhow!("plugin export {name} has no runtime index"))?;
    let mut target = linker
        .instance(name)
        .map_err(|error| anyhow::anyhow!("link plugin instance {name}: {error}"))?;
    link_instance_exports_into(
        engine,
        &mut target,
        store,
        instance,
        &instance_index,
        &exports,
    )
}

fn link_instance_exports_into<T>(
    engine: &Engine,
    linker: &mut wasmtime::component::LinkerInstance<'_, T>,
    store: &mut Store<T>,
    instance: Instance,
    instance_index: &wasmtime::component::ComponentExportIndex,
    exports: &ComponentInstance,
) -> Result<()>
where
    T: 'static,
{
    for (name, export) in exports.exports(engine) {
        match export.ty {
            ComponentItem::ComponentFunc(function) => {
                if function.async_() {
                    bail!("plugin export {name} is async, which this linker cannot proxy yet");
                }
                let index = instance
                    .get_export_index(&mut *store, Some(instance_index), name)
                    .ok_or_else(|| anyhow::anyhow!("plugin export {name} has no runtime index"))?;
                let func = instance
                    .get_func(&mut *store, index)
                    .ok_or_else(|| anyhow::anyhow!("plugin export {name} is not a function"))?;
                linker.func_new(name, move |mut store, _ty, params, results| {
                    func.call(&mut store, params, results)?;
                    Ok(())
                })?;
            }
            ComponentItem::ComponentInstance(nested) => {
                let index = instance
                    .get_export_index(&mut *store, Some(instance_index), name)
                    .ok_or_else(|| anyhow::anyhow!("plugin export {name} has no runtime index"))?;
                let mut target = linker
                    .instance(name)
                    .map_err(|error| anyhow::anyhow!("link plugin instance {name}: {error}"))?;
                link_instance_exports_into(engine, &mut target, store, instance, &index, &nested)?;
            }
            // Interface types (records, enums, variants) are named exports,
            // not values the linker supplies. Wasmtime's typechecker ignores
            // them for the same reason.
            ComponentItem::Type(_) => {}
            _ => bail!("nested plugin export {name} is not a function or instance"),
        }
    }
    Ok(())
}

/// `loam plugin` command.
pub fn cli(args: &[String]) -> Result<()> {
    let mut roots = Vec::new();
    let mut positional = Vec::new();
    let mut json = false;
    let mut allow_unsigned_dev = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => {
                roots.push(PathBuf::from(args.get(i + 1).context("--root DIR")?));
                i += 2;
            }
            "--json" => {
                json = true;
                i += 1;
            }
            "--allow-unsigned-dev" => {
                allow_unsigned_dev = true;
                i += 1;
            }
            value if value.starts_with('-') => bail!("unknown plugin option {value}"),
            value => {
                positional.push(value.to_string());
                i += 1;
            }
        }
    }
    let command = positional.first().map(String::as_str).unwrap_or("list");
    if command == "compose-cached" {
        let root = PathBuf::from(positional.get(1).context("plugin compose-cached ROOT")?);
        let provider = PathBuf::from(
            positional
                .get(2)
                .context("plugin compose-cached ROOT PROVIDER")?,
        );
        let import = positional
            .get(3)
            .context("plugin compose-cached ROOT PROVIDER IMPORT")?;
        let out = PathBuf::from(
            positional
                .get(4)
                .context("plugin compose-cached ROOT PROVIDER IMPORT OUT")?,
        );
        let hit = compose_cached(&root, &provider, import, &default_composition_cache(), &out)?;
        println!("{} cached={hit}", out.display());
        return Ok(());
    }
    if command == "compose" {
        let root = PathBuf::from(positional.get(1).context("plugin compose ROOT")?);
        let provider = PathBuf::from(positional.get(2).context("plugin compose ROOT PROVIDER")?);
        let import = positional
            .get(3)
            .context("plugin compose ROOT PROVIDER IMPORT")?;
        let out = PathBuf::from(
            positional
                .get(4)
                .context("plugin compose ROOT PROVIDER IMPORT OUT")?,
        );
        compose_provider(&root, &provider, import, &out)?;
        println!("{}", out.display());
        return Ok(());
    }
    if command == "pack" {
        let package = PathBuf::from(positional.get(1).context("plugin pack DIR")?);
        let manifest = crate::spore::Manifest::load(&package)?;
        let lock = crate::spore::compute_lock(&package, &manifest)?;
        std::fs::write(package.join(crate::spore::LOCK_NAME), lock.render()).with_context(
            || format!("write {}", package.join(crate::spore::LOCK_NAME).display()),
        )?;
        println!("{}", lock.digest);
        return Ok(());
    }
    if command == "verify"
        && let Some(path) = positional.get(1)
    {
        let entry = inspect_package(Path::new(path), allow_unsigned_dev)?
            .with_context(|| format!("{path} is not a plugin package"))?;
        if json {
            println!("{}", serde_json::to_string_pretty(&entry)?);
        } else {
            println!(
                "plugin ok: {} {} {}",
                entry.id,
                entry.version,
                entry.provides.join(", ")
            );
        }
        return Ok(());
    }

    let registry = if roots.is_empty() {
        PluginRegistry::scan_default_dev(allow_unsigned_dev)?
    } else {
        PluginRegistry::scan_roots_dev(&roots, allow_unsigned_dev)?
    };
    match command {
        "list" => {
            if json {
                let plugins: Vec<_> = registry
                    .interfaces()
                    .map(|(interface, entry)| plugin_row(interface, entry))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "plugins": plugins,
                        "refused": registry.refused(),
                    }))?
                );
            } else {
                for (interface, entry) in registry.interfaces() {
                    println!(
                        "{interface}\t{}\t{}\t{}",
                        entry.id,
                        entry.version,
                        entry.package.display()
                    );
                }
            }
            for refusal in registry.refused() {
                eprintln!("plugin: {}: {}", refusal.name, refusal.reason);
            }
            Ok(())
        }
        "verify" => {
            for refusal in registry.refused() {
                eprintln!("plugin: {}: {}", refusal.name, refusal.reason);
            }
            if !registry.refused().is_empty() {
                bail!("{} plugin package(s) refused", registry.refused().len());
            }
            if json {
                let plugins: Vec<_> = registry
                    .interfaces()
                    .map(|(interface, entry)| plugin_row(interface, entry))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({ "plugins": plugins }))?
                );
            } else {
                println!("plugins ok: {} interfaces", registry.interfaces().count());
            }
            Ok(())
        }
        "inspect" => {
            let target = positional
                .get(1)
                .context("plugin inspect ID-OR-INTERFACE")?;
            let entries = registry.inspect(target);
            if entries.is_empty() {
                bail!("no plugin provides {target:?}");
            }
            let rows: Vec<_> = entries
                .iter()
                .flat_map(|entry| {
                    entry
                        .provides
                        .iter()
                        .map(move |interface| plugin_row(interface, entry))
                })
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for row in rows {
                    println!(
                        "{}\t{}\t{}\t{}\t{}",
                        row["interface"].as_str().unwrap_or_default(),
                        row["provider_id"].as_str().unwrap_or_default(),
                        row["provider_version"].as_str().unwrap_or_default(),
                        row["package"].as_str().unwrap_or_default(),
                        row["kind"].as_str().unwrap_or_default(),
                    );
                }
            }
            Ok(())
        }
        "roots" => {
            for root in registry.roots() {
                println!("{}", root.display());
            }
            Ok(())
        }
        other => bail!("unknown plugin command {other}"),
    }
}

fn plugin_row(interface: &str, entry: &PluginEntry) -> serde_json::Value {
    let kind = if entry.native.is_some() {
        "native-sidecar"
    } else {
        "wasm"
    };
    json!({
        "interface": interface,
        "provider_id": entry.id,
        "provider_name": entry.name,
        "provider_version": entry.version,
        "package": entry.package,
        "module": entry.module,
        "sidecar": entry.sidecar_path.as_ref().map(|path| path.display().to_string()).or(entry.native.clone()),
        "kind": kind,
        "lock_digest": entry.lock_digest,
        "signed": entry.signed,
        "dev": entry.dev,
        "requires": entry.requires,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use wasmtime::{
        Config, Engine, Store,
        component::{Component, Linker},
    };

    const PROVIDER: &str = r#"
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

    const GUEST: &str = r#"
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

    fn manifest() -> String {
        "schema = 1\n[spore]\nid = \"test.echo\"\nname = \"echo\"\nversion = \"0.1.0\"\nlicense = \"MIT\"\nsummary = \"test plugin\"\n[engine]\nsoil = \">=0.1\"\ntarget = \"wasm32-wasip2\"\n[module]\npath = \"module.wasm\"\n[launch]\ndefault = \"canvas\"\nsurfaces = [\"canvas\"]\n".into()
    }

    fn package(root: &Path, name: &str, signed: bool) -> PathBuf {
        let package = root.join(name);
        fs::create_dir_all(package.join("signatures")).unwrap();
        fs::write(
            package.join("module.wasm"),
            wat::parse_str(PROVIDER).unwrap(),
        )
        .unwrap();
        fs::write(package.join("spore.toml"), manifest()).unwrap();
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        if signed {
            fs::write(package.join("signatures/test.asc"), b"test signature").unwrap();
        }
        package
    }

    fn engine() -> Engine {
        let mut config = Config::new();
        config.wasm_component_model(true);
        Engine::new(&config).unwrap()
    }

    #[test]
    fn scans_a_spore_that_exports_a_capability() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), "echo", true);
        let registry = PluginRegistry::scan_roots(&[dir.path().to_path_buf()]).unwrap();
        let entry = registry.get("test:echo/echo@0.1.0").expect("provider");
        assert_eq!(entry.id, "test.echo");
        assert_eq!(entry.provides, vec!["test:echo/echo@0.1.0"]);
    }

    fn package_with_sidecar(root: &Path, name: &str, signed: bool, executable: bool) -> PathBuf {
        let package = package(root, name, signed);
        let manifest_path = package.join("spore.toml");
        let mut manifest = fs::read_to_string(&manifest_path).unwrap();
        manifest.push_str("\n[plugin]\nsidecar = \"bin/helper\"\n");
        fs::write(&manifest_path, manifest).unwrap();
        fs::create_dir_all(package.join("bin")).unwrap();
        let helper = package.join("bin/helper");
        fs::write(&helper, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&helper, fs::Permissions::from_mode(mode)).unwrap();
        }
        let manifest = crate::spore::Manifest::load(&package).unwrap();
        let lock = crate::spore::compute_lock(&package, &manifest).unwrap();
        fs::write(package.join("spore.lock"), lock.render()).unwrap();
        package
    }

    #[test]
    fn a_sidecar_must_import_the_plugin_ipc_interface() {
        let dir = tempfile::tempdir().unwrap();
        let package = package_with_sidecar(dir.path(), "echo", true, true);
        let error = inspect_package(&package, false).unwrap_err().to_string();
        assert!(error.contains("loam:plugin/ipc"), "{error}");
    }

    #[test]
    fn a_sidecar_must_exist_and_be_executable() {
        let dir = tempfile::tempdir().unwrap();
        let package = package_with_sidecar(dir.path(), "echo", true, true);
        fs::remove_file(package.join("bin/helper")).unwrap();
        let error = inspect_package(&package, false).unwrap_err().to_string();
        assert!(error.contains("missing"), "{error}");

        let package = package_with_sidecar(dir.path(), "echo2", true, false);
        let error = inspect_package(&package, false).unwrap_err().to_string();
        assert!(error.contains("not executable"), "{error}");
    }

    #[test]
    fn unsigned_plugins_require_an_explicit_dev_flag() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path(), "echo", false);
        assert!(inspect_package(&package, false).is_err());
        let entry = inspect_package(&package, true).unwrap().unwrap();
        assert!(entry.dev);
        assert!(!entry.signed);
        assert_eq!(entry.lock_digest.len(), 64);
    }

    #[test]
    fn a_stale_lock_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let package = package(dir.path(), "echo", true);
        let manifest = package.join("spore.toml");
        let mut source = fs::read_to_string(&manifest).unwrap();
        source.push_str("\n# changed after the lock was written\n");
        fs::write(&manifest, source).unwrap();
        let error = inspect_package(&package, false).unwrap_err().to_string();
        assert!(error.contains("not sealed"), "{error}");
    }

    #[test]
    fn an_unsigned_provider_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), "echo", false);
        let registry = PluginRegistry::scan_roots(&[dir.path().to_path_buf()]).unwrap();
        assert!(registry.get("test:echo/echo@0.1.0").is_none());
        assert!(
            registry.refused()[0].reason.contains("signatures"),
            "{}",
            registry.refused()[0].reason
        );
    }

    #[test]
    fn a_second_provider_of_one_interface_is_refused() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        package(first.path(), "echo", true);
        package(second.path(), "echo", true);
        let registry =
            PluginRegistry::scan_roots(&[first.path().to_path_buf(), second.path().to_path_buf()])
                .unwrap();
        assert!(registry.get("test:echo/echo@0.1.0").is_some());
        assert!(
            registry
                .refused()
                .iter()
                .any(|refusal| { refusal.reason.contains("already provided") })
        );
    }

    #[test]
    fn dynamic_host_func_in_named_instance_works() {
        let engine = engine();
        let guest = Component::new(&engine, wat::parse_str(GUEST).unwrap()).unwrap();
        let mut linker = Linker::<()>::new(&engine);
        {
            let mut api = linker.instance("test:echo/echo@0.1.0").unwrap();
            api.func_new("answer", |_store, _ty, _params, results| {
                results[0] = wasmtime::component::Val::U32(7);
                Ok(())
            })
            .unwrap();
        }
        let mut store = Store::new(&engine, ());
        let instance = linker.instantiate(&mut store, &guest).unwrap();
        let run = instance
            .get_typed_func::<(), (u32,)>(&mut store, "run")
            .unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), (7,));
    }

    #[test]
    fn composes_a_resource_provider() {
        let engine = engine();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/root.wat");
        let provider = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/logger.wat");
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("composed.wasm");
        compose_provider(&root, &provider, "example:service/logging@0.1.0", &out)
            .expect("compose resource provider");
        Component::from_file(&engine, &out).expect("composed component");
    }

    #[test]
    fn composition_cache_hits_after_first_write() {
        let engine = engine();
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/root.wat");
        let provider = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/composition/resource/logger.wat");
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache");
        let first = dir.path().join("first.wasm");
        let second = dir.path().join("second.wasm");
        assert!(
            !compose_cached(
                &root,
                &provider,
                "example:service/logging@0.1.0",
                &cache,
                &first
            )
            .unwrap()
        );
        assert!(
            compose_cached(
                &root,
                &provider,
                "example:service/logging@0.1.0",
                &cache,
                &second
            )
            .unwrap()
        );
        assert_eq!(
            std::fs::read(&first).unwrap(),
            std::fs::read(&second).unwrap()
        );
        Component::from_file(&engine, &first).expect("cached composed component");
    }

    #[test]
    fn links_only_a_granted_provider() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), "echo", true);
        let registry = PluginRegistry::scan_roots(&[dir.path().to_path_buf()]).unwrap();
        let engine = engine();
        let guest = Component::new(&engine, wat::parse_str(GUEST).unwrap()).unwrap();
        let mut linker = Linker::<()>::new(&engine);
        let mut store = Store::new(&engine, ());
        let linked = registry
            .link_allowed(&engine, &mut linker, &mut store, &guest, &[])
            .unwrap();
        assert!(linked.is_empty());
        let linked = registry
            .link_allowed(
                &engine,
                &mut linker,
                &mut store,
                &guest,
                &["test:echo".to_string()],
            )
            .unwrap();
        assert_eq!(linked, vec!["test:echo/echo@0.1.0"]);
    }

    #[test]
    fn links_a_provider_export_to_a_guest_import() {
        let dir = tempfile::tempdir().unwrap();
        package(dir.path(), "echo", true);
        let registry = PluginRegistry::scan_roots(&[dir.path().to_path_buf()]).unwrap();
        let engine = engine();
        let guest = Component::new(&engine, wat::parse_str(GUEST).unwrap()).unwrap();
        let mut linker = Linker::<()>::new(&engine);
        let mut store = Store::new(&engine, ());
        let linked = registry
            .link(&engine, &mut linker, &mut store, &guest)
            .unwrap();
        assert_eq!(linked, vec!["test:echo/echo@0.1.0"]);
        let instance = linker.instantiate(&mut store, &guest).unwrap();
        let run = instance
            .get_typed_func::<(), (u32,)>(&mut store, "run")
            .unwrap();
        assert_eq!(run.call(&mut store, ()).unwrap(), (42,));
    }
}

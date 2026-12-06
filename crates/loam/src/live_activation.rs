//! Durable live-image activation records.
//!
//! This is host-owned state, not a second package format and not a guest
//! capability. A patch is one bounded safe-point value plus the identity of the
//! exact package it was made against. The active record and the immutable patch
//! documents live in the ordinary VFS namespace, so existing VFS sync can move
//! them and `loamd image start` can replay them after a restart.
//!
//! A patch never replaces `module.wasm`, never adds a grant, and is refused when
//! its package lock digest or module digest does not match the image being
//! started.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub const ACTIVATION_SCHEMA: u32 = 1;
pub const MAX_PATCH_VALUE: u32 = 1_000_000;
pub const ROOT: &str = "loam/images";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Patch {
    pub schema: u32,
    pub spore: String,
    pub base_digest: String,
    pub module_sha256: String,
    pub id: String,
    pub parent: Option<String>,
    pub actor: String,
    pub created_at_ms: u64,
    /// `None` is an explicit return to the component's built-in implementation.
    pub value: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activation {
    pub schema: u32,
    pub spore: String,
    pub base_digest: String,
    pub module_sha256: String,
    pub generation: u64,
    pub patch_id: Option<String>,
    pub patch_digest: Option<String>,
    pub actor: String,
    pub created_at_ms: u64,
    pub value: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivationView {
    pub generation: u64,
    pub patch_id: Option<String>,
    pub patch_digest: Option<String>,
    pub parent: Option<String>,
    pub actor: String,
    pub created_at_ms: u64,
    pub value: Option<u32>,
}

impl Activation {
    pub fn view(&self, parent: Option<String>) -> ActivationView {
        ActivationView {
            generation: self.generation,
            patch_id: self.patch_id.clone(),
            patch_digest: self.patch_digest.clone(),
            parent,
            actor: self.actor.clone(),
            created_at_ms: self.created_at_ms,
            value: self.value,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn spore_key(spore: &str) -> String {
    spore
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

pub const MAX_PATCH_BYTES: usize = 4096;

fn base_path(spore: &str) -> String {
    format!("{ROOT}/{}/", spore_key(spore))
}

pub fn activation_path(spore: &str) -> String {
    format!("{}activation.json", base_path(spore))
}

fn patch_path(spore: &str, id: &str) -> String {
    format!("{}patches/{id}.json", base_path(spore))
}

fn patch_signature_path(spore: &str, id: &str) -> String {
    format!("{}patches/{id}.asc", base_path(spore))
}

fn check_identity(
    spore: &str,
    base_digest: &str,
    module_sha256: &str,
    found_spore: &str,
    found_base: &str,
    found_module: &str,
    what: &str,
) -> Result<()> {
    if found_spore != spore || found_base != base_digest || found_module != module_sha256 {
        bail!(
            "incompatible {what}: expected {spore} base {base_digest} module {module_sha256}, found {found_spore} base {found_base} module {found_module}"
        );
    }
    Ok(())
}

#[cfg(feature = "vfs")]
mod imp {
    use super::*;
    use fungos_vfs::{Expect, Vfs};

    pub struct ActivationStore {
        vfs: Vfs,
        signing_key: Option<String>,
        trusted_keys: Vec<String>,
    }

    impl ActivationStore {
        pub fn open(root: &std::path::Path) -> Result<Self> {
            Self::open_with(root, None, Vec::new())
        }

        pub fn open_with(
            root: &std::path::Path,
            signing_key: Option<String>,
            mut trusted_keys: Vec<String>,
        ) -> Result<Self> {
            if let Some(key) = signing_key.as_deref()
                && !trusted_keys.iter().any(|trusted| trusted == key)
            {
                trusted_keys.push(key.to_string());
            }
            Ok(Self {
                vfs: Vfs::open(root).context("open live activation VFS")?,
                signing_key,
                trusted_keys,
            })
        }

        fn read_bytes(&mut self, path: &str) -> Result<Option<Vec<u8>>> {
            match self
                .vfs
                .file(path)
                .with_context(|| format!("stat activation object {path}"))?
            {
                Some(_) => {
                    Ok(Some(self.vfs.get(path).with_context(|| {
                        format!("read activation object {path}")
                    })?))
                }
                None => Ok(None),
            }
        }

        fn read_json<T: for<'de> Deserialize<'de>>(&mut self, path: &str) -> Result<Option<T>> {
            let Some(bytes) = self.read_bytes(path)? else {
                return Ok(None);
            };
            let value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse activation object {path}"))?;
            Ok(Some(value))
        }

        fn write_json<T: Serialize>(&mut self, path: &str, value: &T) -> Result<Vec<u8>> {
            let bytes = serde_json::to_vec_pretty(value).context("serialize activation object")?;
            self.vfs
                .put(path, &bytes, "application/json", Expect::Any)
                .with_context(|| format!("write activation object {path}"))?;
            Ok(bytes)
        }

        fn write_activation(
            &mut self,
            spore: &str,
            activation: &Activation,
            expected_version: u64,
        ) -> Result<()> {
            let path = activation_path(spore);
            let bytes =
                serde_json::to_vec_pretty(activation).context("serialize activation record")?;
            self.vfs
                .put(
                    &path,
                    &bytes,
                    "application/json",
                    Expect::Version(expected_version),
                )
                .with_context(|| format!("write activation object {path}"))?;
            Ok(())
        }

        fn sign_patch(&mut self, spore: &str, id: &str, payload: &[u8]) -> Result<()> {
            let Some(key) = self.signing_key.as_deref() else {
                if self.trusted_keys.is_empty() {
                    return Ok(());
                }
                bail!("patch {id} is unsigned and this host requires a trusted signature");
            };
            let payload_file = tempfile::NamedTempFile::new().context("create patch temp file")?;
            std::fs::write(payload_file.path(), payload).context("write patch temp file")?;
            let signature_file =
                tempfile::NamedTempFile::new().context("create signature temp file")?;
            crate::spore::sign(payload_file.path(), signature_file.path(), Some(key))
                .context("sign live patch")?;
            let signature = std::fs::read(signature_file.path()).context("read patch signature")?;
            self.vfs
                .put(
                    &patch_signature_path(spore, id),
                    &signature,
                    "application/pgp-signature",
                    Expect::Any,
                )
                .context("write patch signature")?;
            Ok(())
        }

        fn verify_patch(&mut self, spore: &str, id: &str, payload: &[u8]) -> Result<()> {
            if self.trusted_keys.is_empty() {
                return Ok(());
            }
            let signature = self
                .read_bytes(&patch_signature_path(spore, id))?
                .with_context(|| format!("patch {id} is unsigned; trusted patch key required"))?;
            let payload_file = tempfile::NamedTempFile::new().context("create patch temp file")?;
            std::fs::write(payload_file.path(), payload).context("write patch temp file")?;
            let signature_file =
                tempfile::NamedTempFile::new().context("create signature temp file")?;
            std::fs::write(signature_file.path(), &signature).context("write patch signature")?;
            let mut last = None;
            for key in &self.trusted_keys {
                match crate::spore::verify_signature(
                    payload_file.path(),
                    signature_file.path(),
                    None,
                    Some(key),
                ) {
                    Ok(()) => return Ok(()),
                    Err(error) => last = Some(error),
                }
            }
            Err(anyhow::anyhow!(
                "patch {id} signature is not trusted: {}",
                last.map(|error| error.to_string())
                    .unwrap_or_else(|| "no trusted key configured".to_string())
            ))
        }

        pub fn current(
            &mut self,
            spore: &str,
            base_digest: &str,
            module_sha256: &str,
        ) -> Result<Option<Activation>> {
            Ok(self
                .current_with_version(spore, base_digest, module_sha256)?
                .0)
        }

        fn current_with_version(
            &mut self,
            spore: &str,
            base_digest: &str,
            module_sha256: &str,
        ) -> Result<(Option<Activation>, u64)> {
            let path = activation_path(spore);
            let version = self
                .vfs
                .file(&path)
                .with_context(|| format!("stat activation object {path}"))?
                .map_or(0, |entry| entry.version);
            let Some(activation) = self.read_json::<Activation>(&path)? else {
                return Ok((None, version));
            };
            if activation.schema != ACTIVATION_SCHEMA {
                bail!(
                    "unsupported activation schema {} in {path}",
                    activation.schema
                );
            }
            // The first durable activation is generation 2: generation 1 is the
            // built-in image. Anything below that is not a durable fence and
            // must never be applied as if it were.
            if activation.generation < 2 {
                bail!(
                    "activation generation {} is below the first durable fence (2)",
                    activation.generation
                );
            }
            check_identity(
                spore,
                base_digest,
                module_sha256,
                &activation.spore,
                &activation.base_digest,
                &activation.module_sha256,
                "activation",
            )?;
            if let Some(id) = activation.patch_id.as_deref() {
                let patch = self
                    .patch_for(spore, id)
                    .with_context(|| format!("active patch {id} is missing"))?;
                if patch.schema != ACTIVATION_SCHEMA {
                    bail!("unsupported patch schema {} in {id}", patch.schema);
                }
                check_identity(
                    spore,
                    base_digest,
                    module_sha256,
                    &patch.spore,
                    &patch.base_digest,
                    &patch.module_sha256,
                    "patch",
                )?;
                if patch.id != id || patch.value != activation.value {
                    bail!("active patch {id} does not match the activation record");
                }
            } else if activation.value.is_some() {
                bail!("activation has a value but no patch id");
            }
            Ok((Some(activation), version))
        }

        fn patch_for(&mut self, spore: &str, id: &str) -> Result<Patch> {
            let path = patch_path(spore, id);
            let bytes = self
                .read_bytes(&path)?
                .with_context(|| format!("patch {id} is missing"))?;
            if bytes.len() > MAX_PATCH_BYTES {
                bail!("patch {id} exceeds {MAX_PATCH_BYTES} bytes");
            }
            let patch: Patch =
                serde_json::from_slice(&bytes).with_context(|| format!("parse patch {id}"))?;
            if patch.id != id {
                bail!("patch file {id} names a different id");
            }
            if patch.parent.as_deref() == Some(id) {
                bail!("patch {id} names itself as its parent");
            }
            let mut material = patch.clone();
            material.id.clear();
            let expected = hex(Sha256::digest(
                serde_json::to_vec(&material).context("serialize patch material")?,
            ));
            if expected != id {
                bail!("patch {id} content does not match its id");
            }
            self.verify_patch(spore, id, &bytes)?;
            Ok(patch)
        }

        pub fn activate(
            &mut self,
            spore: &str,
            base_digest: &str,
            module_sha256: &str,
            actor: &str,
            value: Option<u32>,
        ) -> Result<(Activation, ActivationView)> {
            if value.is_some_and(|value| value > MAX_PATCH_VALUE) {
                bail!("patch value exceeds the bound {MAX_PATCH_VALUE}");
            }
            let (current, version) =
                self.current_with_version(spore, base_digest, module_sha256)?;
            let created_at_ms = now_ms();
            let parent = current
                .as_ref()
                .and_then(|activation| activation.patch_id.clone());
            let mut patch = Patch {
                schema: ACTIVATION_SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                module_sha256: module_sha256.to_string(),
                id: String::new(),
                parent,
                actor: actor.to_string(),
                created_at_ms,
                value,
            };
            let material = serde_json::to_vec(&patch).context("serialize patch material")?;
            patch.id = hex(Sha256::digest(&material));
            let patch_bytes = self.write_json(&patch_path(spore, &patch.id), &patch)?;
            if patch_bytes.len() > MAX_PATCH_BYTES {
                bail!("patch {} exceeds {MAX_PATCH_BYTES} bytes", patch.id);
            }
            self.sign_patch(spore, &patch.id, &patch_bytes)?;
            self.verify_patch(spore, &patch.id, &patch_bytes)?;
            let patch_digest = hex(Sha256::digest(&patch_bytes));

            let activation = Activation {
                schema: ACTIVATION_SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                module_sha256: module_sha256.to_string(),
                generation: current.as_ref().map_or(2, |current| current.generation + 1),
                patch_id: Some(patch.id.clone()),
                patch_digest: Some(patch_digest),
                actor: actor.to_string(),
                created_at_ms,
                value,
            };
            self.write_activation(spore, &activation, version)?;
            let view = activation.view(patch.parent.clone());
            Ok((activation, view))
        }

        /// Accept a synced desired record on this node, without changing the
        /// patch it names. The actor becomes the local principal that approved
        /// the activation, and the generation advances.
        pub fn adopt(
            &mut self,
            spore: &str,
            base_digest: &str,
            module_sha256: &str,
            actor: &str,
        ) -> Result<(Activation, ActivationView)> {
            let (current, version) =
                self.current_with_version(spore, base_digest, module_sha256)?;
            let current = current.context("no desired activation to approve")?;
            if current.value.is_some_and(|value| value > MAX_PATCH_VALUE) {
                bail!("desired patch value exceeds the bound {MAX_PATCH_VALUE}");
            }
            let parent = match current.patch_id.as_deref() {
                Some(id) => self.patch_for(spore, id)?.parent,
                None => None,
            };
            let activation = Activation {
                schema: ACTIVATION_SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                module_sha256: module_sha256.to_string(),
                generation: current.generation + 1,
                patch_id: current.patch_id,
                patch_digest: current.patch_digest,
                actor: actor.to_string(),
                created_at_ms: now_ms(),
                value: current.value,
            };
            self.write_activation(spore, &activation, version)?;
            let view = activation.view(parent);
            Ok((activation, view))
        }

        pub fn rollback(
            &mut self,
            spore: &str,
            base_digest: &str,
            module_sha256: &str,
            actor: &str,
        ) -> Result<(Activation, ActivationView)> {
            let (current, version) =
                self.current_with_version(spore, base_digest, module_sha256)?;
            let current = current.context("no durable activation to roll back")?;
            let (patch_id, patch_digest, parent, value) = match current.patch_id.as_deref() {
                Some(id) => {
                    let patch = self.patch_for(spore, id)?;
                    match patch.parent.as_deref() {
                        Some(parent_id) => {
                            let parent = self.patch_for(spore, parent_id)?;
                            let bytes = serde_json::to_vec_pretty(&parent)
                                .context("serialize parent patch")?;
                            (
                                Some(parent.id.clone()),
                                Some(hex(Sha256::digest(&bytes))),
                                parent.parent.clone(),
                                parent.value,
                            )
                        }
                        None => (None, None, None, None),
                    }
                }
                None => bail!("the active activation has no patch to roll back from"),
            };
            if value.is_some_and(|value| value > MAX_PATCH_VALUE) {
                bail!("rollback patch value exceeds the bound {MAX_PATCH_VALUE}");
            }
            let activation = Activation {
                schema: ACTIVATION_SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                module_sha256: module_sha256.to_string(),
                generation: current.generation + 1,
                patch_id,
                patch_digest,
                actor: actor.to_string(),
                created_at_ms: now_ms(),
                value,
            };
            self.write_activation(spore, &activation, version)?;
            let view = activation.view(parent);
            Ok((activation, view))
        }
    }
}

#[cfg(not(feature = "vfs"))]
mod imp {
    use super::*;

    pub struct ActivationStore;

    impl ActivationStore {
        pub fn open(_root: &std::path::Path) -> Result<Self> {
            bail!("durable live activation requires the vfs feature")
        }

        pub fn current(
            &mut self,
            _spore: &str,
            _base_digest: &str,
            _module_sha256: &str,
        ) -> Result<Option<Activation>> {
            bail!("durable live activation requires the vfs feature")
        }

        pub fn activate(
            &mut self,
            _spore: &str,
            _base_digest: &str,
            _module_sha256: &str,
            _actor: &str,
            _value: Option<u32>,
        ) -> Result<(Activation, ActivationView)> {
            bail!("durable live activation requires the vfs feature")
        }

        pub fn adopt(
            &mut self,
            _spore: &str,
            _base_digest: &str,
            _module_sha256: &str,
            _actor: &str,
        ) -> Result<(Activation, ActivationView)> {
            bail!("durable live activation requires the vfs feature")
        }

        pub fn rollback(
            &mut self,
            _spore: &str,
            _base_digest: &str,
            _module_sha256: &str,
            _actor: &str,
        ) -> Result<(Activation, ActivationView)> {
            bail!("durable live activation requires the vfs feature")
        }
    }
}

pub use imp::ActivationStore;

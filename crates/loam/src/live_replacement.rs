//! Durable compiled-image artifacts and their activation head.
//!
//! This is a deliberately small layer over the existing VFS/CAS. It stores a
//! complete component artifact by SHA-256, plus one versioned activation head
//! naming the active artifact. It does not add a second store, patch format or
//! daemon. Guest linear memory and Wasm stacks are never migrated; a replacement
//! is a new component instance in the existing Store.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SCHEMA: u32 = 1;
pub const ROOT: &str = "loam/images";
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activation {
    pub schema: u32,
    pub spore: String,
    pub base_digest: String,
    pub base_module_sha256: String,
    pub artifact_sha256: String,
    pub parent_artifact_sha256: Option<String>,
    pub generation: u64,
    pub actor: String,
    pub created_at_ms: u64,
    /// Bounded guest state migrated through the optional state ABI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct View {
    pub generation: u64,
    pub artifact_sha256: String,
    pub parent_artifact_sha256: Option<String>,
    pub actor: String,
    pub created_at_ms: u64,
    pub state: Option<u64>,
}

impl Activation {
    pub fn view(&self) -> View {
        View {
            generation: self.generation,
            artifact_sha256: self.artifact_sha256.clone(),
            parent_artifact_sha256: self.parent_artifact_sha256.clone(),
            actor: self.actor.clone(),
            created_at_ms: self.created_at_ms,
            state: self.state,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn key(spore: &str) -> String {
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

fn base_path(spore: &str) -> String {
    format!("{ROOT}/{}/", key(spore))
}

fn activation_path(spore: &str) -> String {
    format!("{}replacement.json", base_path(spore))
}

fn artifact_path(sha: &str) -> String {
    format!("{ROOT}/artifacts/{sha}.wasm")
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn check_identity(
    spore: &str,
    base_digest: &str,
    base_module_sha256: &str,
    activation: &Activation,
) -> Result<()> {
    if activation.spore != spore
        || activation.base_digest != base_digest
        || activation.base_module_sha256 != base_module_sha256
    {
        bail!(
            "incompatible replacement activation: expected {spore} base {base_digest} module {base_module_sha256}, found {} base {} module {}",
            activation.spore,
            activation.base_digest,
            activation.base_module_sha256
        );
    }
    if activation.schema != SCHEMA {
        bail!("unsupported replacement schema {}", activation.schema);
    }
    if activation.generation < 2 {
        bail!(
            "replacement generation {} is below the first durable fence (2)",
            activation.generation
        );
    }
    if !valid_sha(&activation.artifact_sha256) {
        bail!("replacement artifact sha is not 64-hex");
    }
    if let Some(parent) = &activation.parent_artifact_sha256
        && !valid_sha(parent)
    {
        bail!("replacement parent artifact sha is not 64-hex");
    }
    Ok(())
}

#[cfg(feature = "vfs")]
mod imp {
    use super::*;
    use fungos_vfs::{Expect, Vfs};

    pub struct ReplacementStore {
        vfs: Vfs,
    }

    impl ReplacementStore {
        pub fn open(root: &std::path::Path) -> Result<Self> {
            Ok(Self {
                vfs: Vfs::open(root).context("open replacement VFS")?,
            })
        }

        fn read_json<T: for<'de> Deserialize<'de>>(&mut self, path: &str) -> Result<Option<T>> {
            if self
                .vfs
                .file(path)
                .with_context(|| format!("stat {path}"))?
                .is_none()
            {
                return Ok(None);
            }
            let bytes = self.vfs.get(path).with_context(|| format!("read {path}"))?;
            Ok(Some(
                serde_json::from_slice(&bytes).with_context(|| format!("parse {path}"))?,
            ))
        }

        fn write_json<T: Serialize>(
            &mut self,
            path: &str,
            value: &T,
            expected: Expect,
        ) -> Result<()> {
            let bytes = serde_json::to_vec_pretty(value).context("serialize replacement object")?;
            self.vfs
                .put(path, &bytes, "application/json", expected)
                .with_context(|| format!("write {path}"))?;
            Ok(())
        }

        pub fn current_with_version(
            &mut self,
            spore: &str,
            base_digest: &str,
            base_module_sha256: &str,
        ) -> Result<(Option<Activation>, u64)> {
            let path = activation_path(spore);
            let version = self
                .vfs
                .file(&path)
                .with_context(|| format!("stat {path}"))?
                .map_or(0, |entry| entry.version);
            let Some(activation) = self.read_json::<Activation>(&path)? else {
                return Ok((None, version));
            };
            check_identity(spore, base_digest, base_module_sha256, &activation)?;
            if activation.artifact_sha256 != base_module_sha256 {
                let bytes = self.artifact(&activation.artifact_sha256)?;
                if bytes.len() > MAX_ARTIFACT_BYTES {
                    bail!("replacement artifact exceeds {MAX_ARTIFACT_BYTES} bytes");
                }
            }
            Ok((Some(activation), version))
        }

        pub fn current(
            &mut self,
            spore: &str,
            base_digest: &str,
            base_module_sha256: &str,
        ) -> Result<Option<Activation>> {
            Ok(self
                .current_with_version(spore, base_digest, base_module_sha256)?
                .0)
        }

        pub fn artifact(&mut self, sha: &str) -> Result<Vec<u8>> {
            if !valid_sha(sha) {
                bail!("invalid artifact sha");
            }
            let path = artifact_path(sha);
            let bytes = self
                .vfs
                .get(&path)
                .with_context(|| format!("read artifact {sha}"))?;
            if bytes.len() > MAX_ARTIFACT_BYTES {
                bail!("artifact exceeds {MAX_ARTIFACT_BYTES} bytes");
            }
            let actual = format!("{:x}", Sha256::digest(&bytes));
            if actual != sha {
                bail!("artifact {sha} content hashes to {actual}");
            }
            Ok(bytes)
        }

        pub fn put_artifact(&mut self, sha: &str, bytes: &[u8]) -> Result<()> {
            if !valid_sha(sha) {
                bail!("invalid artifact sha");
            }
            if bytes.len() > MAX_ARTIFACT_BYTES {
                bail!("artifact exceeds {MAX_ARTIFACT_BYTES} bytes");
            }
            let actual = format!("{:x}", Sha256::digest(bytes));
            if actual != sha {
                bail!("artifact content hashes to {actual}, expected {sha}");
            }
            self.vfs
                .put(&artifact_path(sha), bytes, "application/wasm", Expect::Any)
                .with_context(|| format!("write artifact {sha}"))?;
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        pub fn activate(
            &mut self,
            spore: &str,
            base_digest: &str,
            base_module_sha256: &str,
            artifact_sha256: &str,
            parent_artifact_sha256: Option<String>,
            actor: &str,
            expected_version: u64,
            minimum_generation: u64,
            state: Option<u64>,
        ) -> Result<(Activation, View, Vec<u8>)> {
            let bytes = if artifact_sha256 == base_module_sha256 {
                Vec::new()
            } else {
                self.artifact(artifact_sha256)?
            };
            let (current, version) =
                self.current_with_version(spore, base_digest, base_module_sha256)?;
            if version != expected_version {
                bail!("replacement head changed while preparing activation");
            }
            let activation = Activation {
                schema: SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                base_module_sha256: base_module_sha256.to_string(),
                artifact_sha256: artifact_sha256.to_string(),
                parent_artifact_sha256,
                generation: current
                    .as_ref()
                    .map_or(2, |current| current.generation + 1)
                    .max(minimum_generation),
                actor: actor.to_string(),
                created_at_ms: now_ms(),
                state,
            };
            let view = activation.view();
            self.write_json(
                &activation_path(spore),
                &activation,
                Expect::Version(expected_version),
            )?;
            Ok((activation, view, bytes))
        }

        pub fn rollback(
            &mut self,
            spore: &str,
            base_digest: &str,
            base_module_sha256: &str,
            actor: &str,
            minimum_generation: u64,
            state: Option<u64>,
        ) -> Result<(Activation, View, Vec<u8>)> {
            let (current, version) =
                self.current_with_version(spore, base_digest, base_module_sha256)?;
            let current = current.context("no replacement activation to roll back")?;
            let parent = current
                .parent_artifact_sha256
                .clone()
                .context("replacement activation has no parent")?;
            let bytes = if parent == base_module_sha256 {
                Vec::new()
            } else {
                self.artifact(&parent)?
            };
            let activation = Activation {
                schema: SCHEMA,
                spore: spore.to_string(),
                base_digest: base_digest.to_string(),
                base_module_sha256: base_module_sha256.to_string(),
                artifact_sha256: parent,
                parent_artifact_sha256: Some(current.artifact_sha256),
                generation: (current.generation + 1).max(minimum_generation),
                actor: actor.to_string(),
                created_at_ms: now_ms(),
                state,
            };
            let view = activation.view();
            self.write_json(
                &activation_path(spore),
                &activation,
                Expect::Version(version),
            )?;
            Ok((activation, view, bytes))
        }
    }
}

#[cfg(not(feature = "vfs"))]
mod imp {
    use super::*;

    pub struct ReplacementStore;

    impl ReplacementStore {
        pub fn open(_root: &std::path::Path) -> Result<Self> {
            bail!("compiled replacement requires the vfs feature")
        }
        pub fn current(&mut self, _: &str, _: &str, _: &str) -> Result<Option<Activation>> {
            bail!("compiled replacement requires the vfs feature")
        }
        pub fn current_with_version(
            &mut self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<(Option<Activation>, u64)> {
            bail!("compiled replacement requires the vfs feature")
        }
        pub fn artifact(&mut self, _: &str) -> Result<Vec<u8>> {
            bail!("compiled replacement requires the vfs feature")
        }
        pub fn put_artifact(&mut self, _: &str, _: &[u8]) -> Result<()> {
            bail!("compiled replacement requires the vfs feature")
        }
        #[allow(clippy::too_many_arguments)]
        pub fn activate(
            &mut self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: Option<String>,
            _: &str,
            _: u64,
            _: u64,
            _: Option<u64>,
        ) -> Result<(Activation, View, Vec<u8>)> {
            bail!("compiled replacement requires the vfs feature")
        }
        pub fn rollback(
            &mut self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
            _: u64,
            _: Option<u64>,
        ) -> Result<(Activation, View, Vec<u8>)> {
            bail!("compiled replacement requires the vfs feature")
        }
    }
}

pub use imp::ReplacementStore;

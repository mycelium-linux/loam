//! Native Loam sealed-execution boundary for daemon-verified artifacts.
//!
//! This bounded slice consumes the Mycelium daemon contract
//! `mycelium.verified-artifact/1` (Mycelium PR #118, commit
//! `4cf281894de1cd19f5c99a502b7c2dde85942925`). The identity is only available
//! through the crate-sealed [`DaemonVerifiedArtifactAuthority`] boundary: there
//! is no public constructor, no deserializer exposed to guests/callers, no
//! trust-root argument, and no WIT/CLI path. The authenticated Mycelium daemon
//! transport must implement that authority inside this crate when wired; until
//! then this module is a fixture-tested native execution slice, not a claim of
//! production sealing.
//!
//! Sealing means the artifact is opened relative to one directory descriptor
//! with `O_NOFOLLOW`, checked as a regular file, held open while its exact
//! bytes are read once, and matched against the daemon identity's size and
//! SHA-256 digest. The resulting [`SealedArtifact`] compiles from those held
//! bytes only; a path rename/symlink replacement after open cannot redirect
//! execution to different bytes. The sealed identity is also fenced by a
//! nonzero activation epoch; a stale or mismatched epoch is refused before
//! opening bytes. Soil Records CAS consumption remains a separate integration
//! slice.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::Deserialize;
use sha2::{Digest, Sha256};
use wasmtime::Engine;
use wasmtime::component::Component;

/// Schema emitted by Mycelium daemon `VerifiedArtifactIdentity` (PR #118).
pub const DAEMON_IDENTITY_SCHEMA: &str = "mycelium.verified-artifact/1";

/// Upper bound on an artifact this execution slice will read into memory.
pub const MAX_SEALED_ARTIFACT_BYTES: u64 = 128 * 1024 * 1024;

#[allow(dead_code)] // consumed when the authenticated daemon adapter lands
const MAX_IDENTITY_BYTES: usize = 65_536;

/// A daemon-verified artifact receipt consumed by Loam.
///
/// Fields are private and there is deliberately no public constructor or
/// `Deserialize` implementation. Only the crate-private authenticated daemon
/// adapter converts `mycelium.verified-artifact/1` bytes into this type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedArtifactIdentity {
    release_version: String,
    channel: String,
    target: String,
    artifact_digest: String,
    artifact_size: u64,
    signer: String,
    authority_source: DaemonAuthoritySource,
    delegation_id: Option<String>,
    activation_epoch: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DaemonAuthoritySource {
    Root,
    Delegation,
    Legacy,
}

impl VerifiedArtifactIdentity {
    pub const fn schema(&self) -> &'static str {
        DAEMON_IDENTITY_SCHEMA
    }

    pub fn release_version(&self) -> &str {
        &self.release_version
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn target(&self) -> &str {
        &self.target
    }

    pub fn artifact_digest(&self) -> &str {
        &self.artifact_digest
    }

    pub fn artifact_size(&self) -> u64 {
        self.artifact_size
    }

    pub fn signer(&self) -> &str {
        &self.signer
    }

    pub fn authority_source(&self) -> DaemonAuthoritySource {
        self.authority_source
    }

    pub fn delegation_id(&self) -> Option<&str> {
        self.delegation_id.as_deref()
    }

    pub fn activation_epoch(&self) -> u64 {
        self.activation_epoch
    }
}

#[allow(dead_code)] // wire shape for the authenticated daemon adapter
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireVerifiedArtifactIdentity {
    schema: String,
    release_version: String,
    channel: String,
    target: String,
    artifact_digest: String,
    artifact_size: u64,
    signer: String,
    authority_source: String,
    #[serde(default)]
    delegation_id: Option<String>,
    activation_epoch: u64,
}

/// Why Loam refused daemon identity, sealed execution, or compilation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealedExecutionError {
    InvalidIdentity(String),
    Authority(String),
    ActivationEpochMismatch { expected: u64, actual: u64 },
    ArtifactRootUnreadable(String),
    ArtifactSymlink(String),
    ArtifactNotRegular(String),
    ArtifactTooLarge { size: u64, limit: u64 },
    ArtifactUnreadable(String),
    ArtifactSizeMismatch { expected: u64, actual: u64 },
    ArtifactDigestMismatch { expected: String, actual: String },
    ComponentCompile(String),
}

impl fmt::Display for SealedExecutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidIdentity(detail) => {
                write!(formatter, "invalid daemon artifact identity: {detail}")
            }
            Self::Authority(detail) => write!(formatter, "artifact authority failed: {detail}"),
            Self::ActivationEpochMismatch { expected, actual } => write!(
                formatter,
                "stale or mismatched activation epoch: expected {expected}, got {actual}"
            ),
            Self::ArtifactRootUnreadable(detail) => {
                write!(formatter, "artifact root is unreadable: {detail}")
            }
            Self::ArtifactSymlink(path) => write!(formatter, "artifact path is a symlink: {path}"),
            Self::ArtifactNotRegular(path) => {
                write!(formatter, "artifact is not a regular file: {path}")
            }
            Self::ArtifactTooLarge { size, limit } => {
                write!(formatter, "artifact size {size} exceeds limit {limit}")
            }
            Self::ArtifactUnreadable(detail) => {
                write!(formatter, "artifact is unreadable: {detail}")
            }
            Self::ArtifactSizeMismatch { expected, actual } => write!(
                formatter,
                "artifact size {actual} does not match verified size {expected}"
            ),
            Self::ArtifactDigestMismatch { expected, actual } => write!(
                formatter,
                "artifact digest {actual} does not match verified digest {expected}"
            ),
            Self::ComponentCompile(detail) => {
                write!(formatter, "verified component failed to compile: {detail}")
            }
        }
    }
}

impl std::error::Error for SealedExecutionError {}

/// Crate-only seal for the authenticated daemon authority boundary.
///
/// A sibling module in this crate (the native Mycelium daemon adapter) may
/// implement this, but external crates, guests, CLI callers, and Spores cannot
/// construct an authority or inject trust roots.
pub(crate) mod authority_seal {
    pub trait Sealed {}
}

/// Crate-sealed authenticated authority boundary that supplies daemon-verified
/// artifact identities.
///
/// Implementations must only be provided by Loam's authenticated Mycelium
/// daemon integration. This method intentionally takes no trust roots,
/// credentials, or caller-supplied identity bytes.
pub trait DaemonVerifiedArtifactAuthority: authority_seal::Sealed + Send + Sync {
    fn verified_identity(&self) -> Result<VerifiedArtifactIdentity, SealedExecutionError>;
}

#[allow(dead_code)]
fn valid_hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[allow(dead_code)]
fn valid_label(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128 && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Decode and validate the exact `mycelium.verified-artifact/1` contract.
///
/// Crate-private on purpose: only the authenticated daemon adapter may call it.
#[allow(dead_code)] // called by the authenticated daemon adapter when wired
pub(crate) fn parse_daemon_identity_contract(
    bytes: &[u8],
) -> Result<VerifiedArtifactIdentity, SealedExecutionError> {
    if bytes.is_empty() || bytes.len() > MAX_IDENTITY_BYTES {
        return Err(SealedExecutionError::InvalidIdentity(
            "identity payload is empty or exceeds 65536 bytes".into(),
        ));
    }
    let wire: WireVerifiedArtifactIdentity = serde_json::from_slice(bytes)
        .map_err(|error| SealedExecutionError::InvalidIdentity(error.to_string()))?;
    if wire.schema != DAEMON_IDENTITY_SCHEMA {
        return Err(SealedExecutionError::InvalidIdentity(format!(
            "unsupported schema {:?}",
            wire.schema
        )));
    }
    for (name, value) in [
        ("release_version", &wire.release_version),
        ("channel", &wire.channel),
        ("target", &wire.target),
    ] {
        if !valid_label(value) {
            return Err(SealedExecutionError::InvalidIdentity(format!(
                "{name} is empty, over 128 bytes, or contains non-graphic bytes"
            )));
        }
    }
    if !valid_hex64(&wire.artifact_digest) {
        return Err(SealedExecutionError::InvalidIdentity(
            "artifact_digest must be 64 lowercase hexadecimal characters".into(),
        ));
    }
    if wire.artifact_size > MAX_SEALED_ARTIFACT_BYTES {
        return Err(SealedExecutionError::ArtifactTooLarge {
            size: wire.artifact_size,
            limit: MAX_SEALED_ARTIFACT_BYTES,
        });
    }
    if !valid_hex64(&wire.signer) {
        return Err(SealedExecutionError::InvalidIdentity(
            "signer must be 64 lowercase hexadecimal characters".into(),
        ));
    }
    if wire.activation_epoch == 0 {
        return Err(SealedExecutionError::InvalidIdentity(
            "activation_epoch must be nonzero".into(),
        ));
    }
    let authority_source = match wire.authority_source.as_str() {
        "root" => DaemonAuthoritySource::Root,
        "delegation" => DaemonAuthoritySource::Delegation,
        "legacy" => DaemonAuthoritySource::Legacy,
        other => {
            return Err(SealedExecutionError::InvalidIdentity(format!(
                "unknown authority_source {other:?}"
            )));
        }
    };
    match (authority_source, wire.delegation_id.as_deref()) {
        (DaemonAuthoritySource::Delegation, Some(id))
            if !id.trim().is_empty() && id.len() <= 256 => {}
        (DaemonAuthoritySource::Delegation, _) => {
            return Err(SealedExecutionError::InvalidIdentity(
                "delegation authority requires a bounded non-empty delegation_id".into(),
            ));
        }
        (_, Some(_)) => {
            return Err(SealedExecutionError::InvalidIdentity(
                "delegation_id is only valid with delegation authority".into(),
            ));
        }
        (_, None) => {}
    }
    Ok(VerifiedArtifactIdentity {
        release_version: wire.release_version,
        channel: wire.channel,
        target: wire.target,
        artifact_digest: wire.artifact_digest,
        artifact_size: wire.artifact_size,
        signer: wire.signer,
        authority_source,
        delegation_id: wire.delegation_id,
        activation_epoch: wire.activation_epoch,
    })
}

/// An opened, verified artifact whose bytes are held in memory.
///
/// There is intentionally no path retained: compilation can only consume these
/// exact bytes, not reopen a mutable path.
#[derive(Clone, Debug)]
pub struct SealedArtifact {
    identity: VerifiedArtifactIdentity,
    bytes: Vec<u8>,
}

impl SealedArtifact {
    pub fn identity(&self) -> &VerifiedArtifactIdentity {
        &self.identity
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Compile the already sealed bytes into a Wasmtime component.
    ///
    /// No filesystem lookup occurs here; the path used to open the artifact is
    /// no longer referenced.
    pub fn compile_component(&self, engine: &Engine) -> Result<Component, SealedExecutionError> {
        Component::new(engine, &self.bytes)
            .map_err(|error| SealedExecutionError::ComponentCompile(format!("{error:#}")))
    }
}

/// An open descriptor plus its verified identity, before reading bytes.
///
/// Kept crate-visible so path-swap tests can hold the descriptor while the
/// directory entry is replaced, proving reads still come from the opened inode.
pub(crate) struct VerifiedArtifactFile {
    identity: VerifiedArtifactIdentity,
    file: File,
}

#[cfg(unix)]
fn open_artifact_descriptor(
    artifact_root: &Path,
    identity: &VerifiedArtifactIdentity,
) -> Result<File, SealedExecutionError> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let root_c = CString::new(artifact_root.as_os_str().as_bytes())
        .map_err(|_| SealedExecutionError::ArtifactRootUnreadable("NUL in root path".into()))?;
    let digest_c = CString::new(identity.artifact_digest.as_bytes())
        .map_err(|_| SealedExecutionError::InvalidIdentity("NUL in digest".into()))?;

    // Pin the root directory itself. Parent components may be normal system
    // symlinks, but the final root entry must be a real directory.
    let dir_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if dir_fd < 0 {
        return Err(SealedExecutionError::ArtifactRootUnreadable(
            std::io::Error::last_os_error().to_string(),
        ));
    }
    let root_file = unsafe { File::from_raw_fd(dir_fd) };

    // Open only the digest-named entry beneath the pinned root, refusing a
    // symlink in the final component.
    let fd = unsafe {
        libc::openat(
            root_file.as_raw_fd(),
            digest_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Err(SealedExecutionError::ArtifactSymlink(
                identity.artifact_digest.clone(),
            ));
        }
        return Err(SealedExecutionError::ArtifactUnreadable(error.to_string()));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file
        .metadata()
        .map_err(|error| SealedExecutionError::ArtifactUnreadable(error.to_string()))?;
    if !metadata.file_type().is_file() {
        return Err(SealedExecutionError::ArtifactNotRegular(
            identity.artifact_digest.clone(),
        ));
    }
    if metadata.len() > MAX_SEALED_ARTIFACT_BYTES {
        return Err(SealedExecutionError::ArtifactTooLarge {
            size: metadata.len(),
            limit: MAX_SEALED_ARTIFACT_BYTES,
        });
    }
    if metadata.len() != identity.artifact_size {
        return Err(SealedExecutionError::ArtifactSizeMismatch {
            expected: identity.artifact_size,
            actual: metadata.len(),
        });
    }
    Ok(file)
}

pub(crate) fn open_verified_file(
    artifact_root: &Path,
    identity: VerifiedArtifactIdentity,
) -> Result<VerifiedArtifactFile, SealedExecutionError> {
    let file = open_artifact_descriptor(artifact_root, &identity)?;
    Ok(VerifiedArtifactFile { identity, file })
}

impl VerifiedArtifactFile {
    pub(crate) fn read_verified(mut self) -> Result<SealedArtifact, SealedExecutionError> {
        let mut bytes = Vec::new();
        self.file
            .by_ref()
            .take(MAX_SEALED_ARTIFACT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| SealedExecutionError::ArtifactUnreadable(error.to_string()))?;
        let actual_size = bytes.len() as u64;
        if actual_size != self.identity.artifact_size {
            return Err(SealedExecutionError::ArtifactSizeMismatch {
                expected: self.identity.artifact_size,
                actual: actual_size,
            });
        }
        let actual_digest = format!("{:x}", Sha256::digest(&bytes));
        if actual_digest != self.identity.artifact_digest {
            return Err(SealedExecutionError::ArtifactDigestMismatch {
                expected: self.identity.artifact_digest,
                actual: actual_digest,
            });
        }
        Ok(SealedArtifact {
            identity: self.identity,
            bytes,
        })
    }
}

/// Obtain a daemon-verified identity and open its exact bytes under one root.
///
/// There are no trust-root or identity-byte parameters: the authority is the
/// crate-sealed daemon boundary. `expected_epoch` is the current activation
/// epoch from Loam's own state; a stale or mismatched identity epoch is refused
/// before any artifact path is opened.
pub fn open_sealed_artifact(
    authority: &dyn DaemonVerifiedArtifactAuthority,
    artifact_root: &Path,
    expected_epoch: u64,
) -> Result<SealedArtifact, SealedExecutionError> {
    let identity = authority.verified_identity()?;
    if identity.activation_epoch != expected_epoch {
        return Err(SealedExecutionError::ActivationEpochMismatch {
            expected: expected_epoch,
            actual: identity.activation_epoch,
        });
    }
    let file = open_verified_file(artifact_root, identity)?;
    file.read_verified()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    struct FixtureAuthority {
        result: Result<VerifiedArtifactIdentity, SealedExecutionError>,
    }

    impl authority_seal::Sealed for FixtureAuthority {}

    impl DaemonVerifiedArtifactAuthority for FixtureAuthority {
        fn verified_identity(&self) -> Result<VerifiedArtifactIdentity, SealedExecutionError> {
            self.result.clone()
        }
    }

    fn component_bytes() -> Vec<u8> {
        wat::parse_str("(component)").unwrap()
    }

    fn identity_json(artifact: &[u8], epoch: u64) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema": DAEMON_IDENTITY_SCHEMA,
            "release_version": "0.2.31",
            "channel": "canary",
            "target": "x86_64-unknown-linux-gnu",
            "artifact_digest": format!("{:x}", Sha256::digest(artifact)),
            "artifact_size": artifact.len() as u64,
            "signer": "11".repeat(32),
            "authority_source": "delegation",
            "delegation_id": "release-delegation-1",
            "activation_epoch": epoch,
        }))
        .unwrap()
    }

    fn fixture_identity(artifact: &[u8], epoch: u64) -> VerifiedArtifactIdentity {
        parse_daemon_identity_contract(&identity_json(artifact, epoch)).unwrap()
    }

    fn authority_for(identity: VerifiedArtifactIdentity) -> FixtureAuthority {
        FixtureAuthority {
            result: Ok(identity),
        }
    }

    fn write_artifact(root: &Path, identity: &VerifiedArtifactIdentity, bytes: &[u8]) {
        let path = root.join(identity.artifact_digest());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn consumes_exact_mycelium_pr118_contract_and_rejects_tampering() {
        let artifact = component_bytes();
        let bytes = identity_json(&artifact, 4);
        let identity = parse_daemon_identity_contract(&bytes).unwrap();
        assert_eq!(identity.schema(), DAEMON_IDENTITY_SCHEMA);
        assert_eq!(identity.release_version(), "0.2.31");
        assert_eq!(identity.channel(), "canary");
        assert_eq!(identity.target(), "x86_64-unknown-linux-gnu");
        assert_eq!(
            identity.artifact_digest(),
            format!("{:x}", Sha256::digest(&artifact))
        );
        assert_eq!(identity.artifact_size(), artifact.len() as u64);
        assert_eq!(identity.signer(), "11".repeat(32));
        assert_eq!(
            identity.authority_source(),
            DaemonAuthoritySource::Delegation
        );
        assert_eq!(identity.delegation_id(), Some("release-delegation-1"));
        assert_eq!(identity.activation_epoch(), 4);

        let mut forged = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        forged["schema"] = serde_json::json!("mycelium.verified-artifact/2");
        assert!(matches!(
            parse_daemon_identity_contract(&serde_json::to_vec(&forged).unwrap()),
            Err(SealedExecutionError::InvalidIdentity(_))
        ));

        let mut forged = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        forged["activation_epoch"] = serde_json::json!(0);
        assert!(matches!(
            parse_daemon_identity_contract(&serde_json::to_vec(&forged).unwrap()),
            Err(SealedExecutionError::InvalidIdentity(_))
        ));

        let mut forged = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap();
        forged["authority_source"] = serde_json::json!("root");
        assert!(matches!(
            parse_daemon_identity_contract(&serde_json::to_vec(&forged).unwrap()),
            Err(SealedExecutionError::InvalidIdentity(_))
        ));
    }

    #[test]
    fn opens_verified_bytes_and_compiles_the_same_bytes() {
        let dir = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 7);
        write_artifact(dir.path(), &identity, &artifact);
        let authority = authority_for(identity.clone());

        let sealed = open_sealed_artifact(&authority, dir.path(), 7).unwrap();
        assert_eq!(sealed.bytes(), artifact.as_slice());
        assert_eq!(sealed.identity(), &identity);
        let component = sealed.compile_component(&Engine::default()).unwrap();
        drop(component);
    }

    #[test]
    fn stale_activation_epoch_is_refused_before_opening() {
        let dir = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 6);
        write_artifact(dir.path(), &identity, &artifact);
        let authority = authority_for(identity);

        let error = open_sealed_artifact(&authority, dir.path(), 7).unwrap_err();
        assert_eq!(
            error,
            SealedExecutionError::ActivationEpochMismatch {
                expected: 7,
                actual: 6,
            }
        );
    }

    #[test]
    fn symlink_artifact_path_is_rejected() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 1);
        let outside_path = outside.path().join("real.wasm");
        std::fs::write(&outside_path, &artifact).unwrap();
        symlink(&outside_path, dir.path().join(identity.artifact_digest())).unwrap();
        let authority = authority_for(identity);

        let error = open_sealed_artifact(&authority, dir.path(), 1).unwrap_err();
        assert!(matches!(error, SealedExecutionError::ArtifactSymlink(_)));
    }

    #[test]
    fn path_swap_after_descriptor_open_cannot_change_executed_bytes() {
        let dir = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 9);
        let path = dir.path().join(identity.artifact_digest());
        std::fs::write(&path, &artifact).unwrap();

        let opened = open_verified_file(dir.path(), identity.clone()).unwrap();
        let mut other = artifact.clone();
        let first = 0;
        other[first] ^= 0xff;
        let other_digest = format!("{:x}", Sha256::digest(&other));
        assert_ne!(other_digest, identity.artifact_digest());
        assert_eq!(other.len(), artifact.len());

        // Replace the directory entry after the descriptor was pinned. A path
        // re-open would see `other`; our sealed read must use the original fd.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, &other).unwrap();
        let sealed = opened.read_verified().unwrap();
        assert_eq!(sealed.bytes(), artifact.as_slice());
        assert_eq!(sealed.identity(), &identity);
        assert!(sealed.compile_component(&Engine::default()).is_ok());

        // Opening the swapped path afresh must fail the digest check.
        let error = open_sealed_artifact(&authority_for(identity), dir.path(), 9).unwrap_err();
        assert!(matches!(
            error,
            SealedExecutionError::ArtifactDigestMismatch { .. }
        ));
    }

    #[test]
    fn tampered_bytes_and_size_are_rejected() {
        let dir = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 1);
        let mut tampered = artifact.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        write_artifact(dir.path(), &identity, &tampered);
        let error =
            open_sealed_artifact(&authority_for(identity.clone()), dir.path(), 1).unwrap_err();
        assert!(matches!(
            error,
            SealedExecutionError::ArtifactDigestMismatch { .. }
        ));

        write_artifact(dir.path(), &identity, b"short");
        let error = open_sealed_artifact(&authority_for(identity), dir.path(), 1).unwrap_err();
        assert_eq!(
            error,
            SealedExecutionError::ArtifactSizeMismatch {
                expected: artifact.len() as u64,
                actual: 5,
            }
        );
    }

    #[test]
    fn authority_errors_are_propagated_without_fallback_roots() {
        let dir = TempDir::new().unwrap();
        let artifact = component_bytes();
        let identity = fixture_identity(&artifact, 1);
        write_artifact(dir.path(), &identity, &artifact);
        let authority = FixtureAuthority {
            result: Err(SealedExecutionError::Authority("daemon unavailable".into())),
        };
        let error = open_sealed_artifact(&authority, dir.path(), 1).unwrap_err();
        assert_eq!(
            error,
            SealedExecutionError::Authority("daemon unavailable".into())
        );
    }
}

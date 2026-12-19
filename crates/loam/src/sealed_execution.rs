//! Native Loam sealed-execution boundary for daemon-verified artifacts.
//!
//! This bounded slice consumes the Mycelium daemon contract
//! `mycelium.verified-artifact/1` (Mycelium PR #118, commit
//! `4cf281894de1cd19f5c99a502b7c2dde85942925`). The identity is only available
//! through the crate-sealed [`DaemonVerifiedArtifactAuthority`] boundary: there
//! is no public constructor, no deserializer exposed to guests/callers, no
//! trust-root argument, and no WIT/CLI path. The authenticated Mycelium daemon
//! transport adapter (`MyceliumDaemonAuthority`) is crate-private and talks to
//! the owner-only Mycelium daemon Unix socket; it accepts no caller trust roots
//! and checks the daemon socket owner/mode and peer uid before parsing the
//! identity. Wiring sealed bytes into `LiveImage` remains the next slice.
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
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wasmtime::Engine;
use wasmtime::component::Component;

/// Schema emitted by Mycelium daemon `VerifiedArtifactIdentity` (PR #118).
pub const DAEMON_IDENTITY_SCHEMA: &str = "mycelium.verified-artifact/1";

/// Upper bound on an artifact this execution slice will read into memory.
pub const MAX_SEALED_ARTIFACT_BYTES: u64 = 128 * 1024 * 1024;

#[allow(dead_code)]
const MAX_IDENTITY_BYTES: usize = 65_536;
#[allow(dead_code)]
const MAX_DAEMON_RESPONSE_BYTES: usize = MAX_IDENTITY_BYTES + 8192;
#[allow(dead_code)]
const MAX_RELEASE_MANIFEST_BYTES: usize = 16_384;
#[allow(dead_code)]
const DAEMON_IO_TIMEOUT: Duration = Duration::from_secs(15);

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

#[allow(dead_code)]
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
/// Crate-private on purpose: the authenticated daemon adapter calls it after
/// checking the socket owner/mode and peer uid.
#[allow(dead_code)]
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

#[allow(dead_code)]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReleaseManifest {
    version: String,
    channel: String,
    target: String,
    protocol_version: u16,
    artifact_digest: String,
    artifact_size: u64,
    signer: String,
    signature: String,
}

#[allow(dead_code)]
impl WireReleaseManifest {
    fn validate(&self) -> Result<(), SealedExecutionError> {
        for (name, value) in [
            ("version", &self.version),
            ("channel", &self.channel),
            ("target", &self.target),
        ] {
            if !valid_label(value) {
                return Err(SealedExecutionError::Authority(format!(
                    "release manifest {name} is malformed"
                )));
            }
        }
        if !valid_hex64(&self.artifact_digest) {
            return Err(SealedExecutionError::Authority(
                "release manifest artifact_digest is malformed".into(),
            ));
        }
        if self.artifact_size > MAX_SEALED_ARTIFACT_BYTES {
            return Err(SealedExecutionError::ArtifactTooLarge {
                size: self.artifact_size,
                limit: MAX_SEALED_ARTIFACT_BYTES,
            });
        }
        if !valid_hex64(&self.signer) {
            return Err(SealedExecutionError::Authority(
                "release manifest signer is malformed".into(),
            ));
        }
        if self.signature.len() != 128
            || !self
                .signature
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(SealedExecutionError::Authority(
                "release manifest signature is malformed".into(),
            ));
        }
        Ok(())
    }
}

#[allow(dead_code)]
#[derive(Serialize)]
struct DaemonRequest<'a> {
    method: &'static str,
    params: DaemonRequestParams<'a>,
}

#[allow(dead_code)]
#[derive(Serialize)]
struct DaemonRequestParams<'a> {
    release: &'a WireReleaseManifest,
    activation_epoch: u64,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DaemonResponse {
    ok: bool,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[allow(dead_code)]
fn bounded_detail(value: &str) -> String {
    value
        .chars()
        .filter(|ch| *ch >= ' ' && *ch != '\x7f')
        .take(256)
        .collect()
}

#[allow(dead_code)]
fn verify_daemon_peer(peer_uid: u32, own_uid: u32) -> Result<(), SealedExecutionError> {
    if peer_uid != own_uid {
        return Err(SealedExecutionError::Authority(format!(
            "daemon peer uid {peer_uid} does not match current uid {own_uid}"
        )));
    }
    Ok(())
}

#[allow(dead_code)]
fn validate_daemon_socket(path: &Path) -> Result<(), SealedExecutionError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        SealedExecutionError::Authority(format!("mycelium daemon socket unavailable: {error}"))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SealedExecutionError::Authority(
            "mycelium daemon socket must not be a symlink".into(),
        ));
    }
    if !metadata.file_type().is_socket() {
        return Err(SealedExecutionError::Authority(
            "mycelium daemon endpoint is not a Unix socket".into(),
        ));
    }
    let own_uid = unsafe { libc::geteuid() };
    if metadata.uid() != own_uid {
        return Err(SealedExecutionError::Authority(format!(
            "mycelium daemon socket owner {} does not match current uid {own_uid}",
            metadata.uid()
        )));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(SealedExecutionError::Authority(
            "mycelium daemon socket must be owner-only".into(),
        ));
    }
    Ok(())
}

/// Crate-sealed transport adapter over the owner-only Mycelium daemon socket.
///
/// It has no trust-root parameters: the existing daemon socket ownership/mode
/// and OS peer-uid authority bind the channel, and the daemon performs release
/// signature and authority verification under its own boot-loaded policy.
#[allow(dead_code)]
pub(crate) struct MyceliumDaemonAuthority {
    socket: PathBuf,
    release: WireReleaseManifest,
    activation_epoch: u64,
}

#[allow(dead_code)]
impl MyceliumDaemonAuthority {
    /// Build an authority for one signed release manifest and activation epoch.
    ///
    /// The release is only a request selector; the daemon still verifies its
    /// signature, authority, artifact presence, size, and digest. No trust keys
    /// are accepted here.
    pub(crate) fn new(
        socket: impl Into<PathBuf>,
        release_json: &[u8],
        activation_epoch: u64,
    ) -> Result<Self, SealedExecutionError> {
        if activation_epoch == 0 {
            return Err(SealedExecutionError::InvalidIdentity(
                "activation_epoch must be nonzero".into(),
            ));
        }
        if release_json.is_empty() || release_json.len() > MAX_RELEASE_MANIFEST_BYTES {
            return Err(SealedExecutionError::Authority(
                "release manifest payload is empty or exceeds 16384 bytes".into(),
            ));
        }
        let release: WireReleaseManifest =
            serde_json::from_slice(release_json).map_err(|error| {
                SealedExecutionError::Authority(format!("release manifest: {error}"))
            })?;
        release.validate()?;
        Ok(Self {
            socket: socket.into(),
            release,
            activation_epoch,
        })
    }

    fn request_identity(&self) -> Result<VerifiedArtifactIdentity, SealedExecutionError> {
        validate_daemon_socket(&self.socket)?;
        let mut stream = UnixStream::connect(&self.socket).map_err(|error| {
            SealedExecutionError::Authority(format!("connect mycelium daemon failed: {error}"))
        })?;
        let own_uid = unsafe { libc::geteuid() };
        let peer_uid = crate::daemon::peer_uid(&stream).map_err(|error| {
            SealedExecutionError::Authority(format!("authenticate mycelium daemon peer: {error:#}"))
        })?;
        verify_daemon_peer(peer_uid, own_uid)?;
        // Detect a path replacement that raced with connect; the peer uid was
        // checked on the connected socket above, and the endpoint must still
        // be the owner-only socket path.
        validate_daemon_socket(&self.socket)?;
        stream
            .set_read_timeout(Some(DAEMON_IO_TIMEOUT))
            .map_err(|error| {
                SealedExecutionError::Authority(format!("set daemon read timeout: {error}"))
            })?;
        stream
            .set_write_timeout(Some(DAEMON_IO_TIMEOUT))
            .map_err(|error| {
                SealedExecutionError::Authority(format!("set daemon write timeout: {error}"))
            })?;

        let request = DaemonRequest {
            method: "runtime_artifact_admit",
            params: DaemonRequestParams {
                release: &self.release,
                activation_epoch: self.activation_epoch,
            },
        };
        let mut line = serde_json::to_vec(&request).map_err(|error| {
            SealedExecutionError::Authority(format!("serialize admission request: {error}"))
        })?;
        line.push(b'\n');
        stream.write_all(&line).map_err(|error| {
            SealedExecutionError::Authority(format!("write admission request: {error}"))
        })?;
        stream.flush().map_err(|error| {
            SealedExecutionError::Authority(format!("flush admission request: {error}"))
        })?;

        let mut reader = BufReader::new((&stream).take((MAX_DAEMON_RESPONSE_BYTES + 1) as u64));
        let mut response_bytes = Vec::new();
        reader
            .read_until(b'\n', &mut response_bytes)
            .map_err(|error| {
                SealedExecutionError::Authority(format!("read admission response: {error}"))
            })?;
        if response_bytes.is_empty() {
            return Err(SealedExecutionError::Authority(
                "mycelium daemon closed the connection without a response".into(),
            ));
        }
        if response_bytes.len() > MAX_DAEMON_RESPONSE_BYTES || !response_bytes.ends_with(b"\n") {
            return Err(SealedExecutionError::InvalidIdentity(
                "daemon response is missing a newline or exceeds 73728 bytes".into(),
            ));
        }
        response_bytes.pop();
        let response: DaemonResponse =
            serde_json::from_slice(&response_bytes).map_err(|error| {
                SealedExecutionError::InvalidIdentity(format!("invalid daemon response: {error}"))
            })?;
        if response.ok {
            if response.error.is_some() || response.kind.is_some() {
                return Err(SealedExecutionError::InvalidIdentity(
                    "daemon response mixes ok and error fields".into(),
                ));
            }
            let result = response.result.ok_or_else(|| {
                SealedExecutionError::InvalidIdentity(
                    "daemon response is missing verified artifact identity".into(),
                )
            })?;
            let identity_bytes = serde_json::to_vec(&result).map_err(|error| {
                SealedExecutionError::InvalidIdentity(format!(
                    "daemon identity serialization: {error}"
                ))
            })?;
            parse_daemon_identity_contract(&identity_bytes)
        } else {
            if response.result.is_some() || response.error.is_none() || response.kind.is_none() {
                return Err(SealedExecutionError::InvalidIdentity(
                    "daemon error response has malformed fields".into(),
                ));
            }
            let kind = response.kind.as_deref().unwrap_or("unknown");
            let detail = bounded_detail(response.error.as_deref().unwrap_or("unspecified"));
            Err(SealedExecutionError::Authority(format!(
                "mycelium daemon refused runtime artifact admission ({kind}): {detail}"
            )))
        }
    }
}

impl authority_seal::Sealed for MyceliumDaemonAuthority {}

impl DaemonVerifiedArtifactAuthority for MyceliumDaemonAuthority {
    fn verified_identity(&self) -> Result<VerifiedArtifactIdentity, SealedExecutionError> {
        let identity = self.request_identity()?;
        if identity.release_version != self.release.version
            || identity.channel != self.release.channel
            || identity.target != self.release.target
            || identity.artifact_digest != self.release.artifact_digest
            || identity.artifact_size != self.release.artifact_size
            || identity.signer != self.release.signer
        {
            return Err(SealedExecutionError::InvalidIdentity(
                "daemon identity does not match the requested signed release".into(),
            ));
        }
        if identity.activation_epoch != self.activation_epoch {
            return Err(SealedExecutionError::ActivationEpochMismatch {
                expected: self.activation_epoch,
                actual: identity.activation_epoch,
            });
        }
        Ok(identity)
    }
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
        Read::by_ref(&mut self.file)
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

    fn release_manifest_json(artifact: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": "0.2.31",
            "channel": "canary",
            "target": "x86_64-unknown-linux-gnu",
            "protocol_version": 1,
            "artifact_digest": format!("{:x}", Sha256::digest(artifact)),
            "artifact_size": artifact.len() as u64,
            "signer": "11".repeat(32),
            "signature": "22".repeat(64),
        }))
        .unwrap()
    }

    fn daemon_identity_value(artifact: &[u8], epoch: u64) -> serde_json::Value {
        serde_json::json!({
            "schema": DAEMON_IDENTITY_SCHEMA,
            "release_version": "0.2.31",
            "channel": "canary",
            "target": "x86_64-unknown-linux-gnu",
            "artifact_digest": format!("{:x}", Sha256::digest(artifact)),
            "artifact_size": artifact.len() as u64,
            "signer": "11".repeat(32),
            "authority_source": "root",
            "activation_epoch": epoch,
        })
    }

    fn ok_response(identity: serde_json::Value) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "ok": true,
            "result": identity,
        }))
        .unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn error_response(kind: &str, error: &str) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "ok": false,
            "error": error,
            "kind": kind,
        }))
        .unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn spawn_daemon_fixture(
        response: Vec<u8>,
    ) -> (
        PathBuf,
        TempDir,
        std::sync::mpsc::Receiver<String>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Write as _;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::time::Instant;

        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("myceliumd.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() {
                let _ = tx.send(line);
            }
            let mut writer = stream;
            let _ = writer.write_all(&response);
            let _ = writer.flush();
        });
        (socket, dir, rx, handle)
    }

    #[test]
    fn daemon_adapter_consumes_authenticated_contract_and_seals_bytes() {
        let artifact = component_bytes();
        let release = release_manifest_json(&artifact);
        let identity = daemon_identity_value(&artifact, 7);
        let (socket, _socket_dir, requests, server) = spawn_daemon_fixture(ok_response(identity));
        let artifact_dir = TempDir::new().unwrap();
        write_artifact_from_bytes(artifact_dir.path(), &artifact);

        let authority = MyceliumDaemonAuthority::new(&socket, &release, 7).unwrap();
        let sealed = open_sealed_artifact(&authority, artifact_dir.path(), 7).unwrap();
        assert_eq!(sealed.identity().activation_epoch(), 7);
        assert_eq!(
            sealed.identity().artifact_digest(),
            format!("{:x}", Sha256::digest(&artifact))
        );
        assert_eq!(sealed.bytes(), artifact.as_slice());
        assert!(sealed.compile_component(&Engine::default()).is_ok());

        let line = requests.recv_timeout(Duration::from_secs(1)).unwrap();
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["method"], "runtime_artifact_admit");
        assert_eq!(request["params"]["activation_epoch"], 7);
        assert_eq!(
            request["params"]["release"]["artifact_digest"],
            format!("{:x}", Sha256::digest(&artifact))
        );
        assert_eq!(request["params"]["release"]["signer"], "11".repeat(32));
        assert!(request["params"].get("trusted_keys").is_none());
        assert!(request["params"].get("authority_roots").is_none());
        server.join().unwrap();
    }

    fn write_artifact_from_bytes(root: &Path, artifact: &[u8]) {
        std::fs::write(
            root.join(format!("{:x}", Sha256::digest(artifact))),
            artifact,
        )
        .unwrap();
    }

    #[test]
    fn daemon_adapter_fails_closed_on_missing_forged_and_mismatched_identity() {
        let artifact = component_bytes();
        let release = release_manifest_json(&artifact);
        let identity = daemon_identity_value(&artifact, 7);
        let missing = b"{\"ok\":true}\n".to_vec();
        let refusal = error_response("validation", "release signer is not authorized");
        let mut wrong_schema = identity.clone();
        wrong_schema["schema"] = serde_json::json!("mycelium.verified-artifact/2");
        let mut unknown_field = identity.clone();
        unknown_field["trusted_keys"] = serde_json::json!(["deadbeef"]);
        let mut wrong_digest = identity.clone();
        wrong_digest["artifact_digest"] = serde_json::json!("ff".repeat(32));
        let mut stale_epoch = identity.clone();
        stale_epoch["activation_epoch"] = serde_json::json!(6);
        let mut no_newline = ok_response(identity.clone());
        no_newline.pop();
        let mut mixed_envelope = ok_response(identity.clone());
        mixed_envelope.pop();
        let mut mixed: serde_json::Value = serde_json::from_slice(&mixed_envelope).unwrap();
        mixed["error"] = serde_json::json!("forged");
        let mut mixed_bytes = serde_json::to_vec(&mixed).unwrap();
        mixed_bytes.push(b'\n');
        let malformed = b"not-json\n".to_vec();
        let oversized = vec![b'x'; MAX_DAEMON_RESPONSE_BYTES + 2];

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("missing result", missing),
            ("daemon refusal", refusal),
            ("wrong schema", ok_response(wrong_schema)),
            ("unknown field", ok_response(unknown_field)),
            ("wrong release digest", ok_response(wrong_digest)),
            ("stale epoch", ok_response(stale_epoch)),
            ("missing newline", no_newline),
            ("mixed envelope", mixed_bytes),
            ("malformed json", malformed),
            ("oversized response", oversized),
        ];
        for (name, response) in cases {
            let (socket, _dir, _requests, server) = spawn_daemon_fixture(response);
            let authority = MyceliumDaemonAuthority::new(&socket, &release, 7).unwrap();
            let error =
                open_sealed_artifact(&authority, Path::new("/nonexistent-artifact-root"), 7)
                    .unwrap_err();
            match name {
                "daemon refusal" => {
                    assert!(
                        matches!(error, SealedExecutionError::Authority(_)),
                        "{name}: {error:?}"
                    )
                }
                "stale epoch" => assert_eq!(
                    error,
                    SealedExecutionError::ActivationEpochMismatch {
                        expected: 7,
                        actual: 6,
                    },
                    "{name}"
                ),
                _ => assert!(
                    matches!(error, SealedExecutionError::InvalidIdentity(_)),
                    "{name}: {error:?}"
                ),
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn daemon_adapter_authenticates_socket_and_enforces_open_epoch() {
        use std::os::unix::net::UnixListener;

        assert_eq!(
            MyceliumDaemonAuthority::new(
                "/tmp/unused",
                &release_manifest_json(&component_bytes()),
                0
            )
            .err()
            .unwrap(),
            SealedExecutionError::InvalidIdentity("activation_epoch must be nonzero".into())
        );
        assert!(verify_daemon_peer(501, 501).is_ok());
        assert!(matches!(
            verify_daemon_peer(502, 501),
            Err(SealedExecutionError::Authority(_))
        ));

        let missing = Path::new("/definitely/missing/myceliumd.sock");
        let authority =
            MyceliumDaemonAuthority::new(missing, &release_manifest_json(&component_bytes()), 7)
                .unwrap();
        assert!(matches!(
            authority.verified_identity(),
            Err(SealedExecutionError::Authority(_))
        ));

        let regular_dir = TempDir::new().unwrap();
        let regular = regular_dir.path().join("not-a-socket");
        std::fs::write(&regular, b"x").unwrap();
        std::fs::set_permissions(&regular, std::fs::Permissions::from_mode(0o600)).unwrap();
        let authority =
            MyceliumDaemonAuthority::new(&regular, &release_manifest_json(&component_bytes()), 7)
                .unwrap();
        assert!(matches!(
            authority.verified_identity(),
            Err(SealedExecutionError::Authority(_))
        ));

        let link_dir = TempDir::new().unwrap();
        let link = link_dir.path().join("myceliumd.sock");
        symlink(&regular, &link).unwrap();
        let authority =
            MyceliumDaemonAuthority::new(&link, &release_manifest_json(&component_bytes()), 7)
                .unwrap();
        let error = authority.verified_identity().unwrap_err();
        assert!(
            matches!(&error, SealedExecutionError::Authority(detail) if detail.contains("symlink")),
            "{error:?}"
        );

        let open_dir = TempDir::new().unwrap();
        let open_socket = open_dir.path().join("myceliumd.sock");
        let _listener = UnixListener::bind(&open_socket).unwrap();
        std::fs::set_permissions(&open_socket, std::fs::Permissions::from_mode(0o666)).unwrap();
        let authority = MyceliumDaemonAuthority::new(
            &open_socket,
            &release_manifest_json(&component_bytes()),
            7,
        )
        .unwrap();
        let error = authority.verified_identity().unwrap_err();
        assert!(
            matches!(&error, SealedExecutionError::Authority(detail) if detail.contains("owner-only")),
            "{error:?}"
        );

        // A valid authenticated identity for epoch 7 is still refused when
        // Loam's own durable activation expects epoch 8, before touching bytes.
        let artifact = component_bytes();
        let release = release_manifest_json(&artifact);
        let (socket, _dir, _requests, server) =
            spawn_daemon_fixture(ok_response(daemon_identity_value(&artifact, 7)));
        let authority = MyceliumDaemonAuthority::new(&socket, &release, 7).unwrap();
        let error = open_sealed_artifact(&authority, Path::new("/nonexistent-artifact-root"), 8)
            .unwrap_err();
        assert_eq!(
            error,
            SealedExecutionError::ActivationEpochMismatch {
                expected: 8,
                actual: 7,
            }
        );
        server.join().unwrap();
    }
}

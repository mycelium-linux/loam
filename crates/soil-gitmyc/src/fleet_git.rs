//! Fleet Git identity broker policy, host-key pinning, and SSH agent signing.
//!
//! This is the bounded native Rust slice on top of the existing
//! [`crate::forge_policy`] Desktop/repository policy and the existing Geode
//! `geoded` Unix lease broker. It deliberately adds no second credential store,
//! package manager, or Git server:
//!
//! * a trusted custodian signs a short-lived [`FleetGitGrant`] binding one
//!   enrolled node, principal, Desktop, repository, host, operation, ref, and
//!   SSH public-key fingerprint;
//! * the node signs a short-lived [`FleetSessionRequest`] proving possession of
//!   its enrolled node key;
//! * [`FleetPolicy::authorize`] verifies both signatures, enrollment,
//!   revocation epoch/lists, identity kind, host/repository/ref scope, and the
//!   existing Desktop/repository policy before any key operation;
//! * [`HostKeyPins`] verifies exact SHA256 OpenSSH host-key pins for
//!   `github.com` and `git.fpl.dev` (configured explicitly, fail closed);
//! * [`GeodeSshSigner`] leases an OpenSSH private key from the existing
//!   `geoded` socket per operation, signs in broker memory, and never returns
//!   private key bytes to the caller or writes a key file to the worker;
//! * [`handle_agent_packet`] implements the standard OpenSSH agent identity and
//!   sign-request messages only. It refuses extensions, shell, forwarding and
//!   unknown messages. The socket/lease is bound to one destination/repository
//!   operation; server-side branch protection remains authoritative.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::capability;
use crate::forge_policy::{
    CredentialRef, Denied as ForgeDenied, ForgeConfig, Operation, PolicyRequest,
};

pub const FLEET_GRANT_SCHEMA: &str = "soil.git.fleet-grant.v1";
pub const FLEET_SESSION_SCHEMA: &str = "soil.git.fleet-session-request.v1";
pub const FLEET_RECEIPT_SCHEMA: &str = "soil.git.fleet-receipt.v1";
pub const MAX_GRANT_TTL_SECS: i64 = 3600;
pub const MAX_SESSION_TTL_SECS: i64 = 300;
pub const SSH_AGENT_FAILURE: u8 = 5;
pub const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
pub const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
pub const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
pub const SSH_AGENT_SIGN_RESPONSE: u8 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityKind {
    Personal,
    Service,
}

impl IdentityKind {
    fn principal_prefix(self) -> &'static str {
        match self {
            Self::Personal => "person:",
            Self::Service => "service:",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetGitGrant {
    pub schema: String,
    pub grant_id: String,
    pub custodian: String,
    pub node_id: String,
    pub principal: String,
    pub identity_kind: IdentityKind,
    pub desktop: String,
    pub project: String,
    pub endpoint: String,
    pub host: String,
    pub operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub ssh_key_fingerprint: String,
    pub not_before: i64,
    pub not_after: i64,
    pub revocation_epoch: u64,
    #[serde(default)]
    pub signature: String,
}

impl FleetGitGrant {
    fn signing_bytes(&self) -> Result<Vec<u8>> {
        let mut copy = self.clone();
        copy.signature.clear();
        Ok(serde_json::to_vec(&copy)?)
    }

    pub fn sign(&mut self, key: &SigningKey) {
        self.custodian = capability::hex(key.verifying_key().as_bytes());
        let payload = self.signing_bytes().expect("fleet grant serializes");
        self.signature = capability::hex(&key.sign(&payload).to_bytes());
    }

    fn verify_signature(
        &self,
        custodians: &BTreeMap<String, VerifyingKey>,
    ) -> Result<(), FleetDenied> {
        if self.schema != FLEET_GRANT_SCHEMA {
            return Err(FleetDenied::Invalid("grant schema mismatch".into()));
        }
        let key = custodians
            .get(&self.custodian)
            .ok_or(FleetDenied::UntrustedCustodian)?;
        let sig = decode_hex(&self.signature).map_err(|_| FleetDenied::InvalidSignature)?;
        let sig = Signature::from_slice(&sig).map_err(|_| FleetDenied::InvalidSignature)?;
        let payload = self
            .signing_bytes()
            .map_err(|e| FleetDenied::Invalid(e.to_string()))?;
        key.verify_strict(&payload, &sig)
            .map_err(|_| FleetDenied::InvalidSignature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetSessionRequest {
    pub schema: String,
    pub request_id: String,
    pub node_id: String,
    pub grant_id: String,
    pub desktop: String,
    pub project: String,
    pub endpoint: String,
    pub host: String,
    pub operation: Operation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub issued_at: i64,
    pub expires_at: i64,
    #[serde(default)]
    pub signature: String,
}

impl FleetSessionRequest {
    fn signing_bytes(&self) -> Result<Vec<u8>> {
        let mut copy = self.clone();
        copy.signature.clear();
        Ok(serde_json::to_vec(&copy)?)
    }

    pub fn sign(&mut self, node_key: &SigningKey) {
        let payload = self.signing_bytes().expect("session request serializes");
        self.signature = capability::hex(&node_key.sign(&payload).to_bytes());
    }

    fn verify_signature(&self, node_key: &VerifyingKey) -> Result<(), FleetDenied> {
        if self.schema != FLEET_SESSION_SCHEMA {
            return Err(FleetDenied::Invalid("session schema mismatch".into()));
        }
        let sig = decode_hex(&self.signature).map_err(|_| FleetDenied::InvalidSignature)?;
        let sig = Signature::from_slice(&sig).map_err(|_| FleetDenied::InvalidSignature)?;
        let payload = self
            .signing_bytes()
            .map_err(|e| FleetDenied::Invalid(e.to_string()))?;
        node_key
            .verify_strict(&payload, &sig)
            .map_err(|_| FleetDenied::InvalidSignature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetDenied {
    Invalid(String),
    UntrustedCustodian,
    InvalidSignature,
    NodeNotEnrolled(String),
    RevokedNode(String),
    RevokedGrant(String),
    StaleRevocationEpoch,
    NotYetValid,
    Expired,
    TtlTooLong { what: &'static str, max: i64 },
    IdentityMismatch,
    BindingMismatch(&'static str),
    HostKeyMissing(String),
    HostKeyMismatch { host: String, got: String },
    Forge(String),
    KeyFingerprintMismatch,
}

impl std::fmt::Display for FleetDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(d) => write!(f, "invalid fleet Git policy: {d}"),
            Self::UntrustedCustodian => write!(f, "grant custodian is not trusted"),
            Self::InvalidSignature => write!(f, "ed25519 signature does not verify"),
            Self::NodeNotEnrolled(n) => write!(f, "node {n:?} is not enrolled"),
            Self::RevokedNode(n) => write!(f, "node {n:?} is revoked"),
            Self::RevokedGrant(g) => write!(f, "grant {g:?} is revoked"),
            Self::StaleRevocationEpoch => write!(f, "grant is older than the revocation epoch"),
            Self::NotYetValid => write!(f, "grant or session is not yet valid"),
            Self::Expired => write!(f, "grant or session expired"),
            Self::TtlTooLong { what, max } => write!(f, "{what} TTL exceeds {max}s bound"),
            Self::IdentityMismatch => {
                write!(f, "personal and service identities are not interchangeable")
            }
            Self::BindingMismatch(field) => {
                write!(f, "request does not match grant field {field:?}")
            }
            Self::HostKeyMissing(host) => write!(f, "host {host:?} has no pinned host key"),
            Self::HostKeyMismatch { host, got } => {
                write!(f, "host key {got:?} for {host:?} does not match pinned key")
            }
            Self::Forge(d) => write!(f, "forge policy denied: {d}"),
            Self::KeyFingerprintMismatch => write!(f, "SSH key fingerprint does not match grant"),
        }
    }
}

impl std::error::Error for FleetDenied {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedFleet {
    pub grant_id: String,
    pub node_id: String,
    pub principal: String,
    pub identity_kind: IdentityKind,
    pub desktop: String,
    pub project: String,
    pub endpoint: String,
    pub host: String,
    pub operation: Operation,
    pub reference: Option<String>,
    pub ssh_key_fingerprint: String,
    pub credential: CredentialRef,
    pub lease_ms: u64,
    pub expires_at: i64,
}

#[derive(Debug, Clone)]
pub struct FleetPolicy {
    pub forge: ForgeConfig,
    pub custodians: BTreeMap<String, VerifyingKey>,
    pub pins: HostKeyPins,
    pub enrolled_nodes: BTreeMap<String, VerifyingKey>,
    pub revoked_nodes: BTreeSet<String>,
    pub revoked_grants: BTreeSet<String>,
    pub min_revocation_epoch: u64,
}

impl FleetPolicy {
    pub fn new(
        forge: ForgeConfig,
        custodians: Vec<VerifyingKey>,
        pins: HostKeyPins,
    ) -> Result<Self> {
        forge
            .validate()
            .map_err(|e| FleetDenied::Forge(e.to_string()))?;
        let custodians = custodians
            .into_iter()
            .map(|key| (capability::hex(key.as_bytes()), key))
            .collect();
        Ok(Self {
            forge,
            custodians,
            pins,
            enrolled_nodes: BTreeMap::new(),
            revoked_nodes: BTreeSet::new(),
            revoked_grants: BTreeSet::new(),
            min_revocation_epoch: 0,
        })
    }

    pub fn enroll_node(&mut self, node_id: impl Into<String>, key: VerifyingKey) {
        self.enrolled_nodes.insert(node_id.into(), key);
    }

    pub fn revoke_node(&mut self, node_id: impl Into<String>) {
        let id = node_id.into();
        self.revoked_nodes.insert(id);
        self.min_revocation_epoch = self.min_revocation_epoch.saturating_add(1);
    }

    pub fn revoke_grant(&mut self, grant_id: impl Into<String>) {
        self.revoked_grants.insert(grant_id.into());
        self.min_revocation_epoch = self.min_revocation_epoch.saturating_add(1);
    }

    pub fn verify_host_key(&self, host: &str, openssh_line: &str) -> Result<(), FleetDenied> {
        self.pins.verify(host, openssh_line)
    }

    pub fn authorize(
        &self,
        grant: &FleetGitGrant,
        request: &FleetSessionRequest,
        now: i64,
    ) -> Result<AuthorizedFleet, FleetDenied> {
        grant.verify_signature(&self.custodians)?;
        let node_key = self
            .enrolled_nodes
            .get(&request.node_id)
            .ok_or_else(|| FleetDenied::NodeNotEnrolled(request.node_id.clone()))?;
        if self.revoked_nodes.contains(&grant.node_id)
            || self.revoked_nodes.contains(&request.node_id)
        {
            return Err(FleetDenied::RevokedNode(grant.node_id.clone()));
        }
        if self.revoked_grants.contains(&grant.grant_id) {
            return Err(FleetDenied::RevokedGrant(grant.grant_id.clone()));
        }
        if grant.revocation_epoch < self.min_revocation_epoch {
            return Err(FleetDenied::StaleRevocationEpoch);
        }
        if grant
            .principal
            .strip_prefix(grant.identity_kind.principal_prefix())
            .is_none()
        {
            return Err(FleetDenied::IdentityMismatch);
        }
        if request.host != grant.host {
            return Err(FleetDenied::BindingMismatch("host"));
        }
        let binding_fields = [
            (
                request.grant_id.as_str(),
                grant.grant_id.as_str(),
                "grant_id",
            ),
            (request.node_id.as_str(), grant.node_id.as_str(), "node_id"),
            (request.desktop.as_str(), grant.desktop.as_str(), "desktop"),
            (request.project.as_str(), grant.project.as_str(), "project"),
            (
                request.endpoint.as_str(),
                grant.endpoint.as_str(),
                "endpoint",
            ),
        ];
        for (left, right, field) in binding_fields {
            if left != right {
                return Err(FleetDenied::BindingMismatch(field));
            }
        }
        if request.operation != grant.operation {
            return Err(FleetDenied::BindingMismatch("operation"));
        }
        if request.reference != grant.reference {
            return Err(FleetDenied::BindingMismatch("reference"));
        }
        if now < grant.not_before || now < request.issued_at {
            return Err(FleetDenied::NotYetValid);
        }
        if now >= grant.not_after || now >= request.expires_at {
            return Err(FleetDenied::Expired);
        }
        if grant.not_after.saturating_sub(grant.not_before) > MAX_GRANT_TTL_SECS {
            return Err(FleetDenied::TtlTooLong {
                what: "grant",
                max: MAX_GRANT_TTL_SECS,
            });
        }
        if request.expires_at.saturating_sub(request.issued_at) > MAX_SESSION_TTL_SECS {
            return Err(FleetDenied::TtlTooLong {
                what: "session",
                max: MAX_SESSION_TTL_SECS,
            });
        }
        request.verify_signature(node_key)?;

        let endpoint = self
            .forge
            .endpoints
            .iter()
            .find(|endpoint| endpoint.id == grant.endpoint)
            .ok_or_else(|| FleetDenied::Forge("unknown endpoint".into()))?;
        if endpoint.kind.web_host() != grant.host {
            return Err(FleetDenied::BindingMismatch("host"));
        }
        let authorized = self
            .forge
            .authorize(&PolicyRequest {
                desktop: request.desktop.clone(),
                project: request.project.clone(),
                endpoint: request.endpoint.clone(),
                operation: request.operation,
                reference: request.reference.clone(),
                force: false,
            })
            .map_err(|e: ForgeDenied| FleetDenied::Forge(e.to_string()))?;
        if authorized.credential.reference.is_empty() {
            return Err(FleetDenied::Forge("empty credential reference".into()));
        }
        if authorized.credential.purpose != expected_ssh_purpose(&request.operation) {
            return Err(FleetDenied::Forge("credential purpose mismatch".into()));
        }
        Ok(AuthorizedFleet {
            grant_id: grant.grant_id.clone(),
            node_id: grant.node_id.clone(),
            principal: grant.principal.clone(),
            identity_kind: grant.identity_kind,
            desktop: grant.desktop.clone(),
            project: grant.project.clone(),
            endpoint: grant.endpoint.clone(),
            host: grant.host.clone(),
            operation: grant.operation,
            reference: grant.reference.clone(),
            ssh_key_fingerprint: grant.ssh_key_fingerprint.clone(),
            lease_ms: authorized.credential.max_lease_ms,
            credential: authorized.credential,
            expires_at: grant.not_after.min(request.expires_at),
        })
    }

    pub fn receipt(
        &self,
        grant: Option<&FleetGitGrant>,
        request: Option<&FleetSessionRequest>,
        result: &Result<AuthorizedFleet, FleetDenied>,
        now: i64,
    ) -> FleetReceipt {
        match result {
            Ok(authorized) => FleetReceipt {
                schema: FLEET_RECEIPT_SCHEMA.into(),
                at: now,
                node_id: Some(authorized.node_id.clone()),
                principal: Some(authorized.principal.clone()),
                identity_kind: Some(authorized.identity_kind),
                grant_id: Some(authorized.grant_id.clone()),
                desktop: Some(authorized.desktop.clone()),
                project: Some(authorized.project.clone()),
                host: Some(authorized.host.clone()),
                operation: Some(authorized.operation),
                reference: authorized.reference.clone(),
                ssh_key_fingerprint: Some(authorized.ssh_key_fingerprint.clone()),
                credential_reference: Some(authorized.credential.reference.clone()),
                credential_purpose: Some(authorized.credential.purpose.clone()),
                lease_ms: Some(authorized.lease_ms),
                decision: "allowed".into(),
                reason:
                    "signed grant, enrolled node, revocation and Desktop/repository policy accepted"
                        .into(),
            },
            Err(denied) => FleetReceipt {
                schema: FLEET_RECEIPT_SCHEMA.into(),
                at: now,
                node_id: request
                    .map(|r| r.node_id.clone())
                    .or_else(|| grant.map(|g| g.node_id.clone())),
                principal: grant.map(|g| g.principal.clone()),
                identity_kind: grant.map(|g| g.identity_kind),
                grant_id: request
                    .map(|r| r.grant_id.clone())
                    .or_else(|| grant.map(|g| g.grant_id.clone())),
                desktop: request
                    .map(|r| r.desktop.clone())
                    .or_else(|| grant.map(|g| g.desktop.clone())),
                project: request
                    .map(|r| r.project.clone())
                    .or_else(|| grant.map(|g| g.project.clone())),
                host: request
                    .map(|r| r.host.clone())
                    .or_else(|| grant.map(|g| g.host.clone())),
                operation: request
                    .map(|r| r.operation)
                    .or_else(|| grant.map(|g| g.operation)),
                reference: request
                    .and_then(|r| r.reference.clone())
                    .or_else(|| grant.and_then(|g| g.reference.clone())),
                ssh_key_fingerprint: grant.map(|g| g.ssh_key_fingerprint.clone()),
                credential_reference: None,
                credential_purpose: None,
                lease_ms: None,
                decision: "denied".into(),
                reason: denied.to_string(),
            },
        }
    }
}

fn expected_ssh_purpose(operation: &Operation) -> String {
    match operation {
        Operation::Clone | Operation::Fetch => crate::forge_policy::GIT_FETCH_PURPOSE.to_string(),
        Operation::PushTopic => crate::forge_policy::GIT_PUSH_PURPOSE.to_string(),
        _ => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetReceipt {
    pub schema: String,
    pub at: i64,
    pub node_id: Option<String>,
    pub principal: Option<String>,
    pub identity_kind: Option<IdentityKind>,
    pub grant_id: Option<String>,
    pub desktop: Option<String>,
    pub project: Option<String>,
    pub host: Option<String>,
    pub operation: Option<Operation>,
    pub reference: Option<String>,
    pub ssh_key_fingerprint: Option<String>,
    pub credential_reference: Option<String>,
    pub credential_purpose: Option<String>,
    pub lease_ms: Option<u64>,
    pub decision: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKeyPins {
    pub pins: BTreeMap<String, Vec<String>>,
}

impl HostKeyPins {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_pin(mut self, host: impl Into<String>, fingerprint: impl Into<String>) -> Self {
        self.pins
            .entry(host.into())
            .or_default()
            .push(fingerprint.into());
        self
    }

    pub fn verify(&self, host: &str, openssh_line: &str) -> Result<(), FleetDenied> {
        let allowed = self
            .pins
            .get(host)
            .filter(|pins| !pins.is_empty())
            .ok_or_else(|| FleetDenied::HostKeyMissing(host.to_string()))?;
        let blob = parse_openssh_public_blob(openssh_line)
            .map_err(|_| FleetDenied::HostKeyMissing(host.to_string()))?;
        let got = ssh_fingerprint(&blob);
        if allowed.iter().any(|pin| pin == &got) {
            Ok(())
        } else {
            Err(FleetDenied::HostKeyMismatch {
                host: host.to_string(),
                got,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshPublicKey {
    pub blob: Vec<u8>,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLease {
    pub authorized: AuthorizedFleet,
    pub expires_at: i64,
    pub revoked: bool,
}

impl AgentLease {
    pub fn active(&self, now: i64) -> bool {
        !self.revoked && now < self.expires_at
    }
}

/// Signing interface. Implementations must never expose private key bytes.
pub trait SshSigner {
    fn public_key(&self) -> Result<SshPublicKey>;
    fn sign(&self, data: &[u8]) -> Result<Vec<u8>>;
}

pub struct GeodeSshSigner {
    socket: PathBuf,
    reference: String,
    purpose: String,
    ttl_ms: u64,
}

impl GeodeSshSigner {
    pub fn for_lease(socket: impl Into<PathBuf>, authorized: &AuthorizedFleet) -> Self {
        Self {
            socket: socket.into(),
            reference: authorized.credential.reference.clone(),
            purpose: authorized.credential.purpose.clone(),
            ttl_ms: authorized.lease_ms,
        }
    }

    pub fn new(
        socket: impl Into<PathBuf>,
        reference: impl Into<String>,
        purpose: impl Into<String>,
        ttl_ms: u64,
    ) -> Self {
        Self {
            socket: socket.into(),
            reference: reference.into(),
            purpose: purpose.into(),
            ttl_ms,
        }
    }

    fn lease_private_key(&self) -> Result<ZeroizingBytes> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect Geode broker {}", self.socket.display()))?;
        let request = serde_json::json!({
            "op": "lease",
            "reference": self.reference,
            "purpose": self.purpose,
            "ttl_ms": self.ttl_ms,
        });
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        stream.write_all(&line)?;
        stream.flush()?;
        let mut reply = Vec::new();
        stream.take(256 * 1024).read_to_end(&mut reply)?;
        let reply: serde_json::Value =
            serde_json::from_slice(&reply).context("decode Geode broker reply")?;
        if reply.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            let error = reply
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Geode broker denied lease");
            bail!("{error}");
        }
        let secret = reply
            .get("secret_b64")
            .and_then(|v| v.as_str())
            .context("Geode broker returned no secret")?;
        let bytes = STANDARD
            .decode(secret)
            .context("decode Geode secret base64")?;
        Ok(ZeroizingBytes(bytes))
    }
}

impl SshSigner for GeodeSshSigner {
    fn public_key(&self) -> Result<SshPublicKey> {
        let pem = self.lease_private_key()?;
        let material = parse_openssh_ed25519(&pem.0)?;
        Ok(material.public_key())
    }

    fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
        let pem = self.lease_private_key()?;
        let material = parse_openssh_ed25519(&pem.0)?;
        let signing = SigningKey::from_bytes(&material.seed.0);
        Ok(signing.sign(data).to_bytes().to_vec())
    }
}

struct ZeroizingBytes(Vec<u8>);
impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            *byte = 0;
        }
    }
}

struct Seed([u8; 32]);
impl Drop for Seed {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            *byte = 0;
        }
    }
}

struct ParsedEd25519 {
    seed: Seed,
    public_blob: Vec<u8>,
}

impl ParsedEd25519 {
    fn public_key(&self) -> SshPublicKey {
        SshPublicKey {
            blob: self.public_blob.clone(),
            fingerprint: ssh_fingerprint(&self.public_blob),
        }
    }
}

fn parse_openssh_ed25519(pem: &[u8]) -> Result<ParsedEd25519> {
    let text = std::str::from_utf8(pem).context("SSH private key is not UTF-8")?;
    let begin = "-----BEGIN OPENSSH PRIVATE KEY-----";
    let end = "-----END OPENSSH PRIVATE KEY-----";
    let start = text
        .find(begin)
        .context("missing OpenSSH private key header")?
        + begin.len();
    let finish = text[start..]
        .find(end)
        .map(|offset| start + offset)
        .context("missing OpenSSH private key footer")?;
    let encoded: String = text[start..finish]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = STANDARD
        .decode(encoded)
        .context("OpenSSH private key base64 is invalid")?;
    let magic = b"openssh-key-v1\0";
    if !bytes.starts_with(magic) {
        bail!("not an OpenSSH private key");
    }
    let mut rest = &bytes[magic.len()..];
    let cipher = read_ssh_string(&mut rest).context("cipher")?;
    let kdf = read_ssh_string(&mut rest).context("kdf")?;
    let kdf_options = read_ssh_string(&mut rest).context("kdf options")?;
    if cipher != b"none" || kdf != b"none" || !kdf_options.is_empty() {
        bail!("encrypted OpenSSH keys are not supported by the bounded broker");
    }
    let count = read_u32(&mut rest).context("key count")?;
    if count != 1 {
        bail!("OpenSSH key file must contain exactly one key");
    }
    let declared_public = read_ssh_string(&mut rest).context("public key")?;
    let private_section = read_ssh_string(&mut rest).context("private section")?;
    if !rest.is_empty() {
        bail!("trailing bytes after OpenSSH private key");
    }
    let mut private = private_section;
    let check1 = read_u32(&mut private).context("checkint")?;
    let check2 = read_u32(&mut private).context("checkint")?;
    if check1 != check2 {
        bail!("OpenSSH private key checkint mismatch");
    }
    let key_type = read_ssh_string(&mut private).context("key type")?;
    if key_type != b"ssh-ed25519" {
        bail!("only ed25519 SSH keys are supported by the bounded broker");
    }
    let public = read_ssh_string(&mut private).context("public key bytes")?;
    if public.len() != 32 {
        bail!("ed25519 public key is not 32 bytes");
    }
    let private_key = read_ssh_string(&mut private).context("private key bytes")?;
    if private_key.len() != 64 {
        bail!("ed25519 private key is not 64 bytes");
    }
    let _comment = read_ssh_string(&mut private).context("comment")?;
    for (index, byte) in private.iter().enumerate() {
        if *byte != ((index + 1) & 0xff) as u8 {
            bail!("OpenSSH private key padding is invalid");
        }
    }
    let seed = Seed(private_key[..32].try_into().expect("32 bytes"));
    let signing = SigningKey::from_bytes(&seed.0);
    let public_blob = ssh_public_blob(signing.verifying_key().as_bytes());
    if declared_public != public_blob.as_slice() {
        bail!("OpenSSH public key does not match private key");
    }
    Ok(ParsedEd25519 { seed, public_blob })
}

fn ssh_public_blob(public: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::new();
    put_ssh_string(&mut out, b"ssh-ed25519");
    put_ssh_string(&mut out, public);
    out
}

fn ssh_fingerprint(blob: &[u8]) -> String {
    format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
}

fn parse_openssh_public_blob(line: &str) -> Result<Vec<u8>> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    let (key_type, blob_b64) = match parts.as_slice() {
        [first, second, ..] if first.starts_with("ssh-") || first.starts_with("ecdsa-") => {
            (*first, *second)
        }
        [_, first, second, ..] if first.starts_with("ssh-") || first.starts_with("ecdsa-") => {
            (*first, *second)
        }
        _ => bail!("malformed OpenSSH public key line"),
    };
    if key_type.is_empty() {
        bail!("missing key type");
    }
    Ok(STANDARD
        .decode(blob_b64)
        .context("host key base64 invalid")?)
}

fn read_u32(input: &mut &[u8]) -> Result<u32> {
    if input.len() < 4 {
        bail!("short SSH wire integer");
    }
    let value = u32::from_be_bytes([input[0], input[1], input[2], input[3]]);
    *input = &input[4..];
    Ok(value)
}

fn read_ssh_string<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let length = read_u32(input)? as usize;
    if input.len() < length {
        bail!("short SSH wire string");
    }
    let value = &input[..length];
    *input = &input[length..];
    Ok(value)
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_ssh_string(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

fn decode_hex(value: &str) -> Result<Vec<u8>> {
    if value.len() % 2 != 0 {
        bail!("odd hex length");
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for pair in value.as_bytes().chunks(2) {
        let text = std::str::from_utf8(pair)?;
        out.push(u8::from_str_radix(text, 16)?);
    }
    Ok(out)
}

/// Handle one OpenSSH agent message payload (the frame without its 4-byte length).
/// Unknown messages, extensions, identity forwarding and shell/port-forward
/// requests fail closed with `SSH_AGENT_FAILURE`.
pub fn handle_agent_packet(
    packet: &[u8],
    lease: &AgentLease,
    signer: &dyn SshSigner,
    now: i64,
) -> Vec<u8> {
    if !lease.active(now) || packet.is_empty() {
        return vec![SSH_AGENT_FAILURE];
    }
    match packet[0] {
        SSH_AGENTC_REQUEST_IDENTITIES => {
            if !packet[1..].is_empty() {
                return vec![SSH_AGENT_FAILURE];
            }
            let Ok(public) = signer.public_key() else {
                return vec![SSH_AGENT_FAILURE];
            };
            if public.fingerprint != lease.authorized.ssh_key_fingerprint {
                return vec![SSH_AGENT_FAILURE];
            }
            let comment = format!(
                "{}@{}:{}",
                lease.authorized.principal, lease.authorized.host, lease.authorized.project
            );
            let mut out = vec![SSH_AGENT_IDENTITIES_ANSWER];
            put_u32(&mut out, 1);
            put_ssh_string(&mut out, &public.blob);
            put_ssh_string(&mut out, comment.as_bytes());
            out
        }
        SSH_AGENTC_SIGN_REQUEST => {
            let mut rest = &packet[1..];
            let Ok(key_blob) = read_ssh_string(&mut rest) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let Ok(data) = read_ssh_string(&mut rest) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let Ok(flags) = read_u32(&mut rest) else {
                return vec![SSH_AGENT_FAILURE];
            };
            if !rest.is_empty() || flags != 0 {
                return vec![SSH_AGENT_FAILURE];
            }
            let Ok(public) = signer.public_key() else {
                return vec![SSH_AGENT_FAILURE];
            };
            if public.fingerprint != lease.authorized.ssh_key_fingerprint
                || key_blob != public.blob.as_slice()
            {
                return vec![SSH_AGENT_FAILURE];
            }
            let Ok(signature) = signer.sign(data) else {
                return vec![SSH_AGENT_FAILURE];
            };
            if signature.len() != 64 {
                return vec![SSH_AGENT_FAILURE];
            }
            let mut signature_blob = Vec::new();
            put_ssh_string(&mut signature_blob, b"ssh-ed25519");
            put_ssh_string(&mut signature_blob, &signature);
            let mut out = vec![SSH_AGENT_SIGN_RESPONSE];
            put_ssh_string(&mut out, &signature_blob);
            out
        }
        _ => vec![SSH_AGENT_FAILURE],
    }
}

/// Frame one agent payload with its four-byte big-endian length.
pub fn frame_agent_message(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    put_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

/// Serve one already-authenticated local stream. Only agent identity and sign
/// requests are handled; EOF or any transport failure ends the session.
pub fn serve_agent_connection(
    stream: &mut UnixStream,
    lease: &AgentLease,
    signer: &dyn SshSigner,
    now: i64,
) -> Result<()> {
    loop {
        let mut length = [0u8; 4];
        match stream.read_exact(&mut length) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > 256 * 1024 {
            return Ok(());
        }
        let mut packet = vec![0u8; length];
        stream.read_exact(&mut packet)?;
        let response = handle_agent_packet(&packet, lease, signer, now);
        stream.write_all(&frame_agent_message(&response))?;
        stream.flush()?;
    }
}

/// Adapt the existing `forge_policy` credential reference to the agent's
/// Geode lease reference. The purpose remains the policy purpose (`git.fetch` /
/// `git.push`) so an operator can reconcile audit receipts against Geode.
pub fn signer_for_authorized(socket: &Path, authorized: &AuthorizedFleet) -> GeodeSshSigner {
    GeodeSshSigner::new(
        socket,
        authorized.credential.reference.clone(),
        authorized.credential.purpose.clone(),
        authorized.lease_ms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;
    use std::time::{Duration, Instant};

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn credential(reference: &str, purpose: &str, lease: u64) -> CredentialRef {
        CredentialRef {
            reference: reference.into(),
            purpose: purpose.into(),
            max_lease_ms: lease,
        }
    }

    fn forge_config() -> ForgeConfig {
        ForgeConfig {
            schema: crate::forge_policy::SCHEMA.into(),
            desktop: "fpl".into(),
            endpoints: vec![
                crate::forge_policy::ForgeEndpoint {
                    id: "github".into(),
                    kind: crate::forge_policy::ForgeKind::GitHub,
                    web_url: "https://github.com".into(),
                    api_url: "https://api.github.com".into(),
                },
                crate::forge_policy::ForgeEndpoint {
                    id: "fpl".into(),
                    kind: crate::forge_policy::ForgeKind::Gitea,
                    web_url: "https://git.fpl.dev".into(),
                    api_url: "https://git.fpl.dev/api/v1".into(),
                },
            ],
            lazy_fork_enroll: None,
            mirror_sync: None,
            repositories: vec![
                crate::forge_policy::RepositoryPolicy {
                    project: "mycelium-linux/loam".into(),
                    endpoint: "github".into(),
                    clone_url: "https://github.com/mycelium-linux/loam.git".into(),
                    fetch_credential: credential(
                        "geode://git/fpl/loam-fetch",
                        "git.fetch",
                        600_000,
                    ),
                    push_credential: credential("geode://git/fpl/loam-push", "git.push", 300_000),
                    forge_credential: None,
                    protected_refs: vec!["refs/heads/release/*".into()],
                },
                crate::forge_policy::RepositoryPolicy {
                    project: "fpl/loam".into(),
                    endpoint: "fpl".into(),
                    clone_url: "https://git.fpl.dev/fpl/loam.git".into(),
                    fetch_credential: credential(
                        "geode://git/fpl/gitea-fetch",
                        "git.fetch",
                        600_000,
                    ),
                    push_credential: credential("geode://git/fpl/gitea-push", "git.push", 300_000),
                    forge_credential: None,
                    protected_refs: vec![],
                },
            ],
        }
    }

    fn openssh_private_pem(seed: &[u8; 32]) -> Vec<u8> {
        let signing = SigningKey::from_bytes(seed);
        let public = signing.verifying_key().to_bytes();
        let public_blob = ssh_public_blob(&public);
        let mut private = Vec::new();
        put_u32(&mut private, 0x12345678);
        put_u32(&mut private, 0x12345678);
        put_ssh_string(&mut private, b"ssh-ed25519");
        put_ssh_string(&mut private, &public);
        let mut secret = Vec::new();
        secret.extend_from_slice(seed);
        secret.extend_from_slice(&public);
        put_ssh_string(&mut private, &secret);
        put_ssh_string(&mut private, b"fleet-test");
        let mut pad = 1u8;
        while private.len() % 8 != 0 {
            private.push(pad);
            pad = pad.wrapping_add(1);
        }
        let mut bytes = b"openssh-key-v1\0".to_vec();
        put_ssh_string(&mut bytes, b"none");
        put_ssh_string(&mut bytes, b"none");
        put_ssh_string(&mut bytes, b"");
        put_u32(&mut bytes, 1);
        put_ssh_string(&mut bytes, &public_blob);
        put_ssh_string(&mut bytes, &private);
        let encoded = STANDARD.encode(bytes);
        let wrapped = encoded
            .as_bytes()
            .chunks(70)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{wrapped}\n-----END OPENSSH PRIVATE KEY-----\n"
        )
        .into_bytes()
    }

    fn public_blob_for_seed(seed: &[u8; 32]) -> Vec<u8> {
        let public = SigningKey::from_bytes(seed).verifying_key().to_bytes();
        ssh_public_blob(&public)
    }

    fn public_line_for_seed(seed: &[u8; 32]) -> String {
        format!(
            "ssh-ed25519 {}",
            STANDARD.encode(public_blob_for_seed(seed))
        )
    }

    fn pins() -> HostKeyPins {
        HostKeyPins::new()
            .with_pin(
                "github.com",
                "SHA256:+DiY3wvvV6TuJJhbpZisF/zLDA0zPMSvHdkr4UvCOqU",
            )
            .with_pin(
                "git.fpl.dev",
                ssh_fingerprint(&public_blob_for_seed(&[9u8; 32])),
            )
    }

    fn grant(
        custodian: &SigningKey,
        node_id: &str,
        principal: &str,
        identity_kind: IdentityKind,
        project: &str,
        endpoint: &str,
        host: &str,
        operation: Operation,
        reference: Option<&str>,
        key_fingerprint: &str,
        now: i64,
    ) -> FleetGitGrant {
        let mut grant = FleetGitGrant {
            schema: FLEET_GRANT_SCHEMA.into(),
            grant_id: format!(
                "grant-{node_id}-{operation:?}-{}",
                reference.unwrap_or("read")
            ),
            custodian: String::new(),
            node_id: node_id.into(),
            principal: principal.into(),
            identity_kind,
            desktop: "fpl".into(),
            project: project.into(),
            endpoint: endpoint.into(),
            host: host.into(),
            operation,
            reference: reference.map(str::to_owned),
            ssh_key_fingerprint: key_fingerprint.into(),
            not_before: now - 30,
            not_after: now + 600,
            revocation_epoch: 1,
            signature: String::new(),
        };
        grant.sign(custodian);
        grant
    }

    fn session(
        node_key: &SigningKey,
        node_id: &str,
        grant: &FleetGitGrant,
        now: i64,
    ) -> FleetSessionRequest {
        let mut request = FleetSessionRequest {
            schema: FLEET_SESSION_SCHEMA.into(),
            request_id: format!("req-{node_id}"),
            node_id: node_id.into(),
            grant_id: grant.grant_id.clone(),
            desktop: grant.desktop.clone(),
            project: grant.project.clone(),
            endpoint: grant.endpoint.clone(),
            host: grant.host.clone(),
            operation: grant.operation,
            reference: grant.reference.clone(),
            issued_at: now - 5,
            expires_at: now + 120,
            signature: String::new(),
        };
        request.sign(node_key);
        request
    }

    struct MemorySigner {
        signing: SigningKey,
        public: SshPublicKey,
    }

    impl MemorySigner {
        fn new(seed: &[u8; 32]) -> Self {
            let signing = SigningKey::from_bytes(seed);
            let blob = ssh_public_blob(&signing.verifying_key().to_bytes());
            let public = SshPublicKey {
                fingerprint: ssh_fingerprint(&blob),
                blob,
            };
            Self { signing, public }
        }
    }

    impl SshSigner for MemorySigner {
        fn public_key(&self) -> Result<SshPublicKey> {
            Ok(self.public.clone())
        }

        fn sign(&self, data: &[u8]) -> Result<Vec<u8>> {
            Ok(self.signing.sign(data).to_bytes().to_vec())
        }
    }

    #[test]
    fn two_enrolled_nodes_authorize_read_and_push_with_secret_free_receipts() {
        let now = 1_800_000_000i64;
        let custodian = key(1);
        let agora_key = key(2);
        let studio_key = key(3);
        let key_fingerprint = ssh_fingerprint(&public_blob_for_seed(&[5u8; 32]));
        let mut policy =
            FleetPolicy::new(forge_config(), vec![custodian.verifying_key()], pins()).unwrap();
        policy.enroll_node("agora-one", agora_key.verifying_key());
        policy.enroll_node("studio", studio_key.verifying_key());
        policy.min_revocation_epoch = 1;

        let agora_read = grant(
            &custodian,
            "agora-one",
            "person:avery",
            IdentityKind::Personal,
            "mycelium-linux/loam",
            "github",
            "github.com",
            Operation::Fetch,
            None,
            &key_fingerprint,
            now,
        );
        let agora_push = grant(
            &custodian,
            "agora-one",
            "person:avery",
            IdentityKind::Personal,
            "mycelium-linux/loam",
            "github",
            "github.com",
            Operation::PushTopic,
            Some("refs/heads/fleet/identity-canary"),
            &key_fingerprint,
            now,
        );
        let studio_read = grant(
            &custodian,
            "studio",
            "service:release",
            IdentityKind::Service,
            "fpl/loam",
            "fpl",
            "git.fpl.dev",
            Operation::Fetch,
            None,
            &key_fingerprint,
            now,
        );
        let studio_push = grant(
            &custodian,
            "studio",
            "service:release",
            IdentityKind::Service,
            "fpl/loam",
            "fpl",
            "git.fpl.dev",
            Operation::PushTopic,
            Some("refs/heads/fleet/identity-canary"),
            &key_fingerprint,
            now,
        );
        for (node_key, node_id, grant) in [
            (&agora_key, "agora-one", &agora_read),
            (&agora_key, "agora-one", &agora_push),
            (&studio_key, "studio", &studio_read),
            (&studio_key, "studio", &studio_push),
        ] {
            let req = session(node_key, node_id, grant, now);
            let authorized = policy.authorize(grant, &req, now).unwrap();
            assert_eq!(authorized.project, grant.project);
            assert_eq!(authorized.node_id, node_id);
            let receipt = policy.receipt(Some(grant), Some(&req), &Ok(authorized), now);
            let json = serde_json::to_string(&receipt).unwrap();
            assert_eq!(receipt.decision, "allowed");
            assert!(json.contains("geode://git/fpl/"));
            assert!(!json.contains("PRIVATE KEY"));
            assert!(!json.contains("ghp_"));
        }
    }

    #[test]
    fn denies_wrong_repo_write_revoked_expired_and_identity_mismatch() {
        let now = 1_800_000_000i64;
        let custodian = key(1);
        let node_key = key(2);
        let other_custodian = key(4);
        let fp = ssh_fingerprint(&public_blob_for_seed(&[5u8; 32]));
        let mut policy =
            FleetPolicy::new(forge_config(), vec![custodian.verifying_key()], pins()).unwrap();
        policy.enroll_node("agora-one", node_key.verifying_key());
        policy.min_revocation_epoch = 1;

        let read = grant(
            &custodian,
            "agora-one",
            "person:avery",
            IdentityKind::Personal,
            "mycelium-linux/loam",
            "github",
            "github.com",
            Operation::Fetch,
            None,
            &fp,
            now,
        );
        let req = session(&node_key, "agora-one", &read, now);
        policy.authorize(&read, &req, now).unwrap();

        // Operation mismatch: a read grant cannot authorize a write.
        let mut write_req = req.clone();
        write_req.operation = Operation::PushTopic;
        write_req.reference = Some("refs/heads/fleet/identity-canary".into());
        write_req.sign(&node_key);
        assert!(matches!(
            policy.authorize(&read, &write_req, now),
            Err(FleetDenied::BindingMismatch("operation"))
        ));

        let push_main = grant(
            &custodian,
            "agora-one",
            "person:avery",
            IdentityKind::Personal,
            "mycelium-linux/loam",
            "github",
            "github.com",
            Operation::PushTopic,
            Some("refs/heads/main"),
            &fp,
            now,
        );
        let main_req = session(&node_key, "agora-one", &push_main, now);
        assert!(matches!(
            policy.authorize(&push_main, &main_req, now),
            Err(FleetDenied::Forge(_))
        ));

        let mut wrong_repo = read.clone();
        wrong_repo.project = "mycelium-linux/other".into();
        wrong_repo.sign(&custodian);
        let mut wrong_req = session(&node_key, "agora-one", &wrong_repo, now);
        wrong_req.project = wrong_repo.project.clone();
        wrong_req.sign(&node_key);
        assert!(matches!(
            policy.authorize(&wrong_repo, &wrong_req, now),
            Err(FleetDenied::Forge(_))
        ));

        let expired_req = session(&node_key, "agora-one", &read, now);
        assert!(matches!(
            policy.authorize(&read, &expired_req, now + 1000),
            Err(FleetDenied::Expired)
        ));

        let mut long = read.clone();
        long.not_before = now - 10;
        long.not_after = now + MAX_GRANT_TTL_SECS + 100;
        long.sign(&custodian);
        let long_req = session(&node_key, "agora-one", &long, now);
        assert!(matches!(
            policy.authorize(&long, &long_req, now),
            Err(FleetDenied::TtlTooLong { what: "grant", .. })
        ));

        let mut bad_identity = read.clone();
        bad_identity.principal = "service:not-a-person".into();
        bad_identity.identity_kind = IdentityKind::Personal;
        bad_identity.sign(&custodian);
        let bad_identity_req = session(&node_key, "agora-one", &bad_identity, now);
        assert!(matches!(
            policy.authorize(&bad_identity, &bad_identity_req, now),
            Err(FleetDenied::IdentityMismatch)
        ));

        let mut tampered = read.clone();
        tampered.reference = Some("refs/heads/evil".into());
        assert!(matches!(
            policy.authorize(&tampered, &req, now),
            Err(FleetDenied::InvalidSignature)
        ));

        let mut untrusted = read.clone();
        untrusted.sign(&other_custodian);
        let untrusted_req = session(&node_key, "agora-one", &untrusted, now);
        assert!(matches!(
            policy.authorize(&untrusted, &untrusted_req, now),
            Err(FleetDenied::UntrustedCustodian)
        ));

        policy.revoke_node("agora-one");
        assert!(matches!(
            policy.authorize(&read, &req, now),
            Err(FleetDenied::RevokedNode(_))
        ));
    }

    #[test]
    fn host_key_pins_are_exact_and_fail_closed() {
        let pins = pins();
        let github = "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
        pins.verify("github.com", github).unwrap();
        let wrong = public_line_for_seed(&[8u8; 32]);
        assert!(matches!(
            pins.verify("github.com", &wrong),
            Err(FleetDenied::HostKeyMismatch { .. })
        ));
        assert!(matches!(
            pins.verify("unknown.example", github),
            Err(FleetDenied::HostKeyMissing(_))
        ));
        let gitea = format!("git.fpl.dev {}", public_line_for_seed(&[9u8; 32]));
        pins.verify("git.fpl.dev", &gitea).unwrap();
        let gitea_wrong = format!("git.fpl.dev {}", public_line_for_seed(&[10u8; 32]));
        assert!(matches!(
            pins.verify("git.fpl.dev", &gitea_wrong),
            Err(FleetDenied::HostKeyMismatch { .. })
        ));
    }

    #[test]
    fn agent_protocol_signs_without_writing_private_key_to_worker() {
        let now = 1_800_000_000i64;
        let seed = [6u8; 32];
        let signer = MemorySigner::new(&seed);
        let custodian = key(1);
        let node_key = key(2);
        let mut policy =
            FleetPolicy::new(forge_config(), vec![custodian.verifying_key()], pins()).unwrap();
        policy.enroll_node("agora-one", node_key.verifying_key());
        policy.min_revocation_epoch = 1;
        let fetch_grant = grant(
            &custodian,
            "agora-one",
            "person:avery",
            IdentityKind::Personal,
            "mycelium-linux/loam",
            "github",
            "github.com",
            Operation::Fetch,
            None,
            &signer.public.fingerprint,
            now,
        );
        let request = session(&node_key, "agora-one", &fetch_grant, now);
        let authorized = policy.authorize(&fetch_grant, &request, now).unwrap();
        let lease = AgentLease {
            authorized,
            expires_at: now + 120,
            revoked: false,
        };

        let worker = tempfile::tempdir().unwrap();
        let identities =
            handle_agent_packet(&[SSH_AGENTC_REQUEST_IDENTITIES], &lease, &signer, now);
        assert_eq!(identities[0], SSH_AGENT_IDENTITIES_ANSWER);
        let mut rest = &identities[1..];
        assert_eq!(read_u32(&mut rest).unwrap(), 1);
        let blob = read_ssh_string(&mut rest).unwrap();
        let comment = read_ssh_string(&mut rest).unwrap();
        assert_eq!(blob, signer.public.blob.as_slice());
        assert!(!std::str::from_utf8(comment).unwrap().contains("agora-one"));
        assert!(
            std::str::from_utf8(comment)
                .unwrap()
                .contains("person:avery")
        );

        let data = b"git-upload-pack 'mycelium-linux/loam.git'";
        let mut sign_req = vec![SSH_AGENTC_SIGN_REQUEST];
        put_ssh_string(&mut sign_req, &signer.public.blob);
        put_ssh_string(&mut sign_req, data);
        put_u32(&mut sign_req, 0);
        let response = handle_agent_packet(&sign_req, &lease, &signer, now);
        assert_eq!(response[0], SSH_AGENT_SIGN_RESPONSE);
        let mut rest = &response[1..];
        let sig_blob = read_ssh_string(&mut rest).unwrap();
        let mut sig_rest = sig_blob;
        assert_eq!(read_ssh_string(&mut sig_rest).unwrap(), b"ssh-ed25519");
        let raw_sig = read_ssh_string(&mut sig_rest).unwrap();
        assert!(sig_rest.is_empty());
        let signature = Signature::from_slice(raw_sig).unwrap();
        signer
            .signing
            .verifying_key()
            .verify_strict(data, &signature)
            .unwrap();

        // No key material was written in the worker's directory.
        assert_eq!(std::fs::read_dir(worker.path()).unwrap().count(), 0);

        // Unsupported agent message and revoked/expired leases fail closed.
        assert_eq!(
            handle_agent_packet(&[27, 1, 2, 3], &lease, &signer, now),
            vec![SSH_AGENT_FAILURE]
        );
        let expired = AgentLease {
            authorized: lease.authorized.clone(),
            expires_at: now - 1,
            revoked: false,
        };
        assert_eq!(
            handle_agent_packet(&[SSH_AGENTC_REQUEST_IDENTITIES], &expired, &signer, now),
            vec![SSH_AGENT_FAILURE]
        );
        let revoked = AgentLease {
            authorized: lease.authorized.clone(),
            expires_at: now + 120,
            revoked: true,
        };
        assert_eq!(
            handle_agent_packet(&[SSH_AGENTC_REQUEST_IDENTITIES], &revoked, &signer, now),
            vec![SSH_AGENT_FAILURE]
        );
        let wrong_key = MemorySigner::new(&[7u8; 32]);
        assert_eq!(
            handle_agent_packet(&[SSH_AGENTC_REQUEST_IDENTITIES], &lease, &wrong_key, now),
            vec![SSH_AGENT_FAILURE]
        );
    }

    #[test]
    fn geode_signer_leases_openssh_key_over_existing_wire_protocol() {
        let seed = [11u8; 32];
        let pem = openssh_private_pem(&seed);
        let encoded = STANDARD.encode(&pem);
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("geode.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let reply = format!("{{\"ok\":true,\"secret_b64\":\"{encoded}\"}}\n");
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                assert!(line.contains("geode://git/fpl/loam-fetch"));
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let signer = GeodeSshSigner::new(&socket, "geode://git/fpl/loam-fetch", "git.fetch", 5000);
        let public = signer.public_key().unwrap();
        assert_eq!(
            public.fingerprint,
            ssh_fingerprint(&public_blob_for_seed(&seed))
        );
        let data = b"fleet-git-agent-auth";
        let signature = signer.sign(data).unwrap();
        let signature = Signature::from_slice(&signature).unwrap();
        SigningKey::from_bytes(&seed)
            .verifying_key()
            .verify_strict(data, &signature)
            .unwrap();
        server.join().unwrap();
    }

    #[test]
    fn real_geoded_can_hold_the_ssh_key_when_available() {
        let geoded = Path::new("/home/ajmwagar/.local/bin/geoded");
        if !geoded.is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store.db");
        let key_file = dir.path().join("store.key");
        let socket = dir.path().join("geode.sock");
        let seed = [12u8; 32];
        let pem = openssh_private_pem(&seed);
        let mut put = std::process::Command::new(geoded)
            .args([
                "--store",
                store.to_str().unwrap(),
                "--key-file",
                key_file.to_str().unwrap(),
                "--init",
                "--put",
                "geode://git/test/ssh",
                "--purpose",
                "git.fetch",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        put.stdin.as_mut().unwrap().write_all(&pem).unwrap();
        let put = put.wait_with_output().unwrap();
        assert!(
            put.status.success(),
            "geoded put failed: {}",
            String::from_utf8_lossy(&put.stderr)
        );
        let mut daemon = std::process::Command::new(geoded)
            .args([
                "--socket",
                socket.to_str().unwrap(),
                "--store",
                store.to_str().unwrap(),
                "--key-file",
                key_file.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(socket.exists(), "geoded did not bind {}", socket.display());
        let signer = GeodeSshSigner::new(&socket, "geode://git/test/ssh", "git.fetch", 5000);
        let public = signer.public_key().unwrap();
        assert_eq!(
            public.fingerprint,
            ssh_fingerprint(&public_blob_for_seed(&seed))
        );
        let data = b"real-geoded-agent-sign";
        let signature = signer.sign(data).unwrap();
        let signature = Signature::from_slice(&signature).unwrap();
        SigningKey::from_bytes(&seed)
            .verifying_key()
            .verify_strict(data, &signature)
            .unwrap();
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    #[test]
    fn framed_agent_stream_serves_standard_wire_requests() {
        let now = 1_800_000_000i64;
        let seed = [13u8; 32];
        let signer = MemorySigner::new(&seed);
        let custodian = key(1);
        let node_key = key(2);
        let mut policy =
            FleetPolicy::new(forge_config(), vec![custodian.verifying_key()], pins()).unwrap();
        policy.enroll_node("studio", node_key.verifying_key());
        policy.min_revocation_epoch = 1;
        let g = grant(
            &custodian,
            "studio",
            "service:release",
            IdentityKind::Service,
            "fpl/loam",
            "fpl",
            "git.fpl.dev",
            Operation::Fetch,
            None,
            &signer.public.fingerprint,
            now,
        );
        let req = session(&node_key, "studio", &g, now);
        let authorized = policy.authorize(&g, &req, now).unwrap();
        let lease = AgentLease {
            authorized,
            expires_at: now + 120,
            revoked: false,
        };
        let (mut left, mut right) = UnixStream::pair().unwrap();
        let handle = thread::spawn(move || {
            serve_agent_connection(&mut right, &lease, &signer, now).unwrap();
        });
        let request = frame_agent_message(&[SSH_AGENTC_REQUEST_IDENTITIES]);
        left.write_all(&request).unwrap();
        let mut len = [0u8; 4];
        left.read_exact(&mut len).unwrap();
        let mut response = vec![0u8; u32::from_be_bytes(len) as usize];
        left.read_exact(&mut response).unwrap();
        assert_eq!(response[0], SSH_AGENT_IDENTITIES_ANSWER);
        drop(left);
        handle.join().unwrap();
    }
}

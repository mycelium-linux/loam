//! Bound consent requests and decisions.
//!
//! This is the additive, typed path for a consent request that may be approved
//! on any eligible trusted device. It does not replace the existing local
//! [`crate::Broker`] and does not create a second grant or identity system.
//! The host supplies the canonical grant/revocation view through
//! [`ConsentTrust`]; this module only validates one exact request/decision pair.
//!
//! Step-up is deliberately narrow in this increment. A host-verified local
//! human presence can approve. WebAuthn/TOTP variants exist so callers can
//! express the requirement, but they are rejected until a relying-party
//! verifier and independent user verification are wired. No OTP code or
//! credential is accepted here, and an agent cannot approve its own request.

use crate::{Effect, Scope};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

/// Longest bound request lifetime accepted by this increment.
pub const MAX_BOUND_LIFETIME_MS: u64 = 300_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Human,
    Agent,
    Service,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceMethod {
    /// Host-verified local human presence. This is the only method this
    /// increment accepts.
    LocalHostPresence,
    /// Reserved for a future fpl-auth WebAuthn RP result with UV.
    WebAuthnUv,
    /// Reserved for a future fpl-auth TOTP verifier.
    Totp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialCode {
    InvalidRequest,
    Expired,
    NotYetValid,
    DecisionAfterExpiry,
    BindingMismatch,
    AgentCannotApprove,
    SelfApproval,
    ApproverNotAuthorized,
    ApproverRevoked,
    StepUpUnavailable,
    Replay,
    ScopeTooBroad,
    DeniedByApprover,
    StorageUnavailable,
}

impl DenialCode {
    pub fn remediation(self) -> &'static str {
        match self {
            Self::InvalidRequest => "Fix the request binding and submit a new request.",
            Self::Expired => "Request a new approval; this one has expired.",
            Self::NotYetValid => "Check the host clock or request a new approval.",
            Self::DecisionAfterExpiry => "Request a new approval; the decision arrived too late.",
            Self::BindingMismatch => {
                "Recreate the request with the exact resource, action and nonce."
            }
            Self::AgentCannotApprove => "Approve from a human trusted device, not the agent.",
            Self::SelfApproval => "Approve from a different human presence or trusted device.",
            Self::ApproverNotAuthorized => {
                "Use a trusted device with an active consent.approve grant."
            }
            Self::ApproverRevoked => "Use another trusted device or re-enroll the approver.",
            Self::StepUpUnavailable => {
                "Use host-verified local presence; WebAuthn/TOTP verification is not wired yet."
            }
            Self::Replay => "Request a new nonce; this decision was already consumed.",
            Self::ScopeTooBroad => "Approve once or use the narrower requested scope.",
            Self::DeniedByApprover => {
                "Request a narrower scope or ask the owner for a new request."
            }
            Self::StorageUnavailable => {
                "Check replay-store permissions and disk, then retry; do not approve without durable replay protection."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Denial {
    pub code: DenialCode,
    pub remediation: String,
}

impl Denial {
    fn new(code: DenialCode) -> Self {
        Self {
            code,
            remediation: code.remediation().into(),
        }
    }
}

/// One exact request. Every field is mandatory and is bound into the decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundRequest {
    pub request_id: String,
    /// Agent/Spore/service identity that asked.
    pub requester: String,
    pub requester_kind: ActorKind,
    /// Device where the requester runs.
    pub requester_device: String,
    /// Human/organization principal authorizing the request.
    pub principal: String,
    /// Target node/service. The approver never needs to access it.
    pub target: String,
    pub resource: String,
    pub action: String,
    pub payload_digest: String,
    pub effects: Vec<Effect>,
    pub scope: Scope,
    /// Device/service audience eligible to decide.
    pub audience: String,
    pub nonce: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

/// Who approved, on which device, and what presence was verified.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approver {
    pub device_id: String,
    pub principal: String,
    pub actor_id: String,
    pub actor_kind: ActorKind,
    pub presence_method: PresenceMethod,
    pub presence_verified_at_ms: u64,
}

/// A decision carries the full binding, not only a request id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundDecision {
    pub request_id: String,
    pub requester: String,
    pub principal: String,
    pub target: String,
    pub resource: String,
    pub action: String,
    pub payload_digest: String,
    pub audience: String,
    pub nonce: String,
    pub allowed: bool,
    pub scope: Scope,
    pub reason: Option<String>,
    pub approver: Approver,
    pub decided_at_ms: u64,
}

/// Host-owned access to canonical grants and revocation evidence.
///
/// The host implements this over the existing Mycelium access view. This module
/// does not issue, persist or enumerate grants.
pub trait ConsentTrust {
    /// True only when this principal/device has an active `consent.approve`
    /// grant and the device is eligible for this request.
    fn approver_authorized(&self, request: &BoundRequest, approver: &Approver, now_ms: u64)
    -> bool;

    /// True when the principal, device, or approving grant is revoked.
    fn approver_revoked(&self, request: &BoundRequest, approver: &Approver, now_ms: u64) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedApproval {
    pub request_id: String,
    pub scope: Scope,
    pub approver_device: String,
    pub decided_at_ms: u64,
}

/// Single-use nonce/request cache. Entries are pruned after their request
/// expiry, so a replay cannot be hidden behind an old timestamp.
#[derive(Debug, Default)]
pub struct ReplayCache {
    consumed: BTreeMap<(String, String), u64>,
}

/// Durable or in-memory replay protection used by [`authorize_decision`].
pub trait ReplayGuard {
    fn consume(
        &mut self,
        request_id: &str,
        nonce: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), Denial>;
}

impl ReplayGuard for ReplayCache {
    fn consume(
        &mut self,
        request_id: &str,
        nonce: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), Denial> {
        self.consume(request_id, nonce, expires_at_ms, now_ms)
    }
}

const REPLAY_FILE_VERSION: u32 = 1;
const MAX_REPLAY_ENTRIES: usize = 65_536;

#[derive(Debug, Serialize, Deserialize)]
struct ReplayEntry {
    request_id: String,
    nonce: String,
    expires_at_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ReplayFile {
    version: u32,
    entries: Vec<ReplayEntry>,
}

/// Root-owned, atomically replaced replay journal. The file contains request
/// ids/nonces/expiry only; no request payload, credential or decision reason.
#[derive(Debug)]
pub struct FileReplayCache {
    path: PathBuf,
    consumed: BTreeMap<(String, String), u64>,
}

impl FileReplayCache {
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        if !path.exists() {
            return Ok(Self {
                path,
                consumed: BTreeMap::new(),
            });
        }
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("inspect replay store {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "replay store {} must be a regular file",
                path.display()
            ));
        }
        let file: ReplayFile = serde_json::from_slice(
            &fs::read(&path)
                .map_err(|error| format!("read replay store {}: {error}", path.display()))?,
        )
        .map_err(|error| format!("parse replay store {}: {error}", path.display()))?;
        if file.version != REPLAY_FILE_VERSION {
            return Err(format!(
                "replay store {} has unsupported version {}",
                path.display(),
                file.version
            ));
        }
        if file.entries.len() > MAX_REPLAY_ENTRIES {
            return Err(format!(
                "replay store {} exceeds {} entries",
                path.display(),
                MAX_REPLAY_ENTRIES
            ));
        }
        let mut consumed = BTreeMap::new();
        for entry in file.entries {
            if entry.request_id.is_empty() || entry.nonce.is_empty() {
                return Err(format!(
                    "replay store {} has an empty entry",
                    path.display()
                ));
            }
            if consumed
                .insert((entry.request_id, entry.nonce), entry.expires_at_ms)
                .is_some()
            {
                return Err(format!(
                    "replay store {} has a duplicate entry",
                    path.display()
                ));
            }
        }
        Ok(Self { path, consumed })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.consumed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.consumed.is_empty()
    }

    pub fn is_consumed(&self, request_id: &str, nonce: &str) -> bool {
        self.consumed
            .contains_key(&(request_id.to_owned(), nonce.to_owned()))
    }

    fn persist(&self) -> Result<(), Denial> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| Denial::new(DenialCode::StorageUnavailable))?;
        fs::create_dir_all(parent).map_err(|_| Denial::new(DenialCode::StorageUnavailable))?;
        let entries = self
            .consumed
            .iter()
            .map(|((request_id, nonce), expires_at_ms)| ReplayEntry {
                request_id: request_id.clone(),
                nonce: nonce.clone(),
                expires_at_ms: *expires_at_ms,
            })
            .collect();
        let bytes = serde_json::to_vec(&ReplayFile {
            version: REPLAY_FILE_VERSION,
            entries,
        })
        .map_err(|_| Denial::new(DenialCode::StorageUnavailable))?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(Denial::new(DenialCode::StorageUnavailable));
        }
        let temporary = self.path.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            self.consumed.len()
        ));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|_| Denial::new(DenialCode::StorageUnavailable))?;
        let result = (|| {
            file.write_all(&bytes)
                .map_err(|_| Denial::new(DenialCode::StorageUnavailable))?;
            file.sync_all()
                .map_err(|_| Denial::new(DenialCode::StorageUnavailable))?;
            fs::rename(&temporary, &self.path)
                .map_err(|_| Denial::new(DenialCode::StorageUnavailable))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

impl ReplayGuard for FileReplayCache {
    fn consume(
        &mut self,
        request_id: &str,
        nonce: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), Denial> {
        self.consumed.retain(|_, expiry| *expiry > now_ms);
        let key = (request_id.to_owned(), nonce.to_owned());
        if self.consumed.contains_key(&key) {
            return Err(Denial::new(DenialCode::Replay));
        }
        if self.consumed.len() >= MAX_REPLAY_ENTRIES {
            return Err(Denial::new(DenialCode::StorageUnavailable));
        }
        self.consumed.insert(key, expires_at_ms);
        if let Err(error) = self.persist() {
            // A failed write must not leave a non-durable allow in memory.
            self.consumed
                .remove(&(request_id.to_owned(), nonce.to_owned()));
            return Err(error);
        }
        Ok(())
    }
}

impl ReplayCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn consume(
        &mut self,
        request_id: &str,
        nonce: &str,
        expires_at_ms: u64,
        now_ms: u64,
    ) -> Result<(), Denial> {
        self.consumed.retain(|_, expires_at| *expires_at > now_ms);
        let key = (request_id.to_owned(), nonce.to_owned());
        if self.consumed.contains_key(&key) {
            return Err(Denial::new(DenialCode::Replay));
        }
        self.consumed.insert(key, expires_at_ms);
        Ok(())
    }

    pub fn is_consumed(&self, request_id: &str, nonce: &str) -> bool {
        self.consumed
            .contains_key(&(request_id.to_owned(), nonce.to_owned()))
    }

    pub fn len(&self) -> usize {
        self.consumed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.consumed.is_empty()
    }
}

pub fn validate_request(request: &BoundRequest, now_ms: u64) -> Result<(), Denial> {
    let required = [
        (&request.request_id, "request_id"),
        (&request.requester, "requester"),
        (&request.requester_device, "requester_device"),
        (&request.principal, "principal"),
        (&request.target, "target"),
        (&request.resource, "resource"),
        (&request.action, "action"),
        (&request.payload_digest, "payload_digest"),
        (&request.audience, "audience"),
        (&request.nonce, "nonce"),
    ];
    if required.iter().any(|(value, _)| value.trim().is_empty())
        || request.request_id.len() > 128
        || request.nonce.len() < 16
        || request.nonce.len() > 128
        || request.effects.is_empty()
        || request.expires_at_ms <= request.issued_at_ms
        || request.expires_at_ms.saturating_sub(request.issued_at_ms) > MAX_BOUND_LIFETIME_MS
    {
        return Err(Denial::new(DenialCode::InvalidRequest));
    }
    if now_ms < request.issued_at_ms {
        return Err(Denial::new(DenialCode::NotYetValid));
    }
    if now_ms >= request.expires_at_ms {
        return Err(Denial::new(DenialCode::Expired));
    }
    Ok(())
}

/// Validate one exact decision, check canonical trust/revocation, consume the
/// nonce, and return the approval that a caller may lower into an existing
/// grant/action path.
pub fn authorize_decision<R: ReplayGuard + ?Sized>(
    request: &BoundRequest,
    decision: &BoundDecision,
    trust: &dyn ConsentTrust,
    replay: &mut R,
    now_ms: u64,
) -> Result<ValidatedApproval, Denial> {
    validate_request(request, now_ms)?;

    if decision.request_id != request.request_id
        || decision.requester != request.requester
        || decision.principal != request.principal
        || decision.target != request.target
        || decision.resource != request.resource
        || decision.action != request.action
        || decision.payload_digest != request.payload_digest
        || decision.audience != request.audience
        || decision.nonce != request.nonce
    {
        return Err(Denial::new(DenialCode::BindingMismatch));
    }
    if !decision.allowed {
        return Err(Denial::new(DenialCode::DeniedByApprover));
    }
    if decision.decided_at_ms < request.issued_at_ms {
        return Err(Denial::new(DenialCode::NotYetValid));
    }
    if decision.decided_at_ms > now_ms || decision.decided_at_ms >= request.expires_at_ms {
        return Err(Denial::new(DenialCode::DecisionAfterExpiry));
    }
    if decision.approver.actor_kind != ActorKind::Human {
        return Err(Denial::new(DenialCode::AgentCannotApprove));
    }
    if decision.approver.actor_id == request.requester {
        return Err(Denial::new(DenialCode::SelfApproval));
    }
    if decision.approver.principal != request.principal {
        return Err(Denial::new(DenialCode::ApproverNotAuthorized));
    }
    if decision.approver.presence_method != PresenceMethod::LocalHostPresence {
        return Err(Denial::new(DenialCode::StepUpUnavailable));
    }
    if decision.approver.presence_verified_at_ms < request.issued_at_ms
        || decision.approver.presence_verified_at_ms > decision.decided_at_ms
    {
        return Err(Denial::new(DenialCode::BindingMismatch));
    }
    if trust.approver_revoked(request, &decision.approver, now_ms) {
        return Err(Denial::new(DenialCode::ApproverRevoked));
    }
    if !trust.approver_authorized(request, &decision.approver, now_ms) {
        return Err(Denial::new(DenialCode::ApproverNotAuthorized));
    }
    if !scope_fits(decision.scope, request.scope) {
        return Err(Denial::new(DenialCode::ScopeTooBroad));
    }

    replay.consume(
        &request.request_id,
        &request.nonce,
        request.expires_at_ms,
        now_ms,
    )?;
    Ok(ValidatedApproval {
        request_id: request.request_id.clone(),
        scope: decision.scope,
        approver_device: decision.approver.device_id.clone(),
        decided_at_ms: decision.decided_at_ms,
    })
}

fn scope_fits(approved: Scope, requested: Scope) -> bool {
    match requested {
        Scope::Once => matches!(approved, Scope::Once),
        Scope::Session => matches!(approved, Scope::Once | Scope::Session),
        Scope::Persistent => true,
        Scope::Until(limit) => match approved {
            Scope::Once => true,
            Scope::Until(value) => value <= limit,
            Scope::Session | Scope::Persistent => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    struct Trust {
        allowed: BTreeSet<(String, String)>,
        revoked: BTreeSet<(String, String)>,
    }

    impl Trust {
        fn new() -> Self {
            Self {
                allowed: BTreeSet::new(),
                revoked: BTreeSet::new(),
            }
        }

        fn allow(mut self, principal: &str, device: &str) -> Self {
            self.allowed.insert((principal.into(), device.into()));
            self
        }

        fn revoke(mut self, principal: &str, device: &str) -> Self {
            self.revoked.insert((principal.into(), device.into()));
            self
        }
    }

    impl ConsentTrust for Trust {
        fn approver_authorized(
            &self,
            _request: &BoundRequest,
            approver: &Approver,
            _now_ms: u64,
        ) -> bool {
            self.allowed
                .contains(&(approver.principal.clone(), approver.device_id.clone()))
        }

        fn approver_revoked(
            &self,
            _request: &BoundRequest,
            approver: &Approver,
            _now_ms: u64,
        ) -> bool {
            self.revoked
                .contains(&(approver.principal.clone(), approver.device_id.clone()))
        }
    }

    fn request() -> BoundRequest {
        BoundRequest {
            request_id: "req-1".into(),
            requester: "agent:mail".into(),
            requester_kind: ActorKind::Agent,
            requester_device: "studio".into(),
            principal: "oidc:https://sso.fpl.dev#avery".into(),
            target: "batty".into(),
            resource: "mail:compose".into(),
            action: "mail.send".into(),
            payload_digest: "sha256:payload".into(),
            effects: vec![Effect::External],
            scope: Scope::Once,
            audience: "approval".into(),
            nonce: "0123456789abcdef".into(),
            issued_at_ms: 100,
            expires_at_ms: 1_000,
        }
    }

    fn decision() -> BoundDecision {
        BoundDecision {
            request_id: "req-1".into(),
            requester: "agent:mail".into(),
            principal: "oidc:https://sso.fpl.dev#avery".into(),
            target: "batty".into(),
            resource: "mail:compose".into(),
            action: "mail.send".into(),
            payload_digest: "sha256:payload".into(),
            audience: "approval".into(),
            nonce: "0123456789abcdef".into(),
            allowed: true,
            scope: Scope::Once,
            reason: None,
            approver: Approver {
                device_id: "studio".into(),
                principal: "oidc:https://sso.fpl.dev#avery".into(),
                actor_id: "human:avery".into(),
                actor_kind: ActorKind::Human,
                presence_method: PresenceMethod::LocalHostPresence,
                presence_verified_at_ms: 200,
            },
            decided_at_ms: 200,
        }
    }

    #[test]
    fn same_device_human_presence_can_approve_but_agent_cannot() {
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");
        let mut replay = ReplayCache::new();
        let result = authorize_decision(&request(), &decision(), &trust, &mut replay, 300).unwrap();
        assert_eq!(result.approver_device, "studio");

        let mut agent = decision();
        agent.approver.actor_kind = ActorKind::Agent;
        let err = authorize_decision(&request(), &agent, &trust, &mut ReplayCache::new(), 300)
            .unwrap_err();
        assert_eq!(err.code, DenialCode::AgentCannotApprove);
        assert!(!err.remediation.is_empty());

        let mut same_actor = decision();
        same_actor.approver.actor_id = "agent:mail".into();
        let err = authorize_decision(
            &request(),
            &same_actor,
            &trust,
            &mut ReplayCache::new(),
            300,
        )
        .unwrap_err();
        assert_eq!(err.code, DenialCode::SelfApproval);
    }

    #[test]
    fn another_trusted_device_is_eligible_without_target_access() {
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "neo");
        let mut other = decision();
        other.approver.device_id = "neo".into();
        let result =
            authorize_decision(&request(), &other, &trust, &mut ReplayCache::new(), 300).unwrap();
        assert_eq!(result.approver_device, "neo");
    }

    #[test]
    fn expiry_replay_and_revocation_fail_closed() {
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");
        let mut replay = ReplayCache::new();
        assert_eq!(
            authorize_decision(&request(), &decision(), &trust, &mut replay, 1_000)
                .unwrap_err()
                .code,
            DenialCode::Expired
        );
        authorize_decision(&request(), &decision(), &trust, &mut replay, 300).unwrap();
        let err =
            authorize_decision(&request(), &decision(), &trust, &mut replay, 300).unwrap_err();
        assert_eq!(err.code, DenialCode::Replay);

        let revoked = Trust::new()
            .allow("oidc:https://sso.fpl.dev#avery", "studio")
            .revoke("oidc:https://sso.fpl.dev#avery", "studio");
        let err = authorize_decision(
            &request(),
            &decision(),
            &revoked,
            &mut ReplayCache::new(),
            300,
        )
        .unwrap_err();
        assert_eq!(err.code, DenialCode::ApproverRevoked);
    }

    #[test]
    fn binding_scope_and_explicit_denial_are_actionable() {
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");
        let mut mismatch = decision();
        mismatch.resource = "mail:other".into();
        let err = authorize_decision(&request(), &mismatch, &trust, &mut ReplayCache::new(), 300)
            .unwrap_err();
        assert_eq!(err.code, DenialCode::BindingMismatch);

        let mut broad = decision();
        broad.scope = Scope::Persistent;
        let err = authorize_decision(&request(), &broad, &trust, &mut ReplayCache::new(), 300)
            .unwrap_err();
        assert_eq!(err.code, DenialCode::ScopeTooBroad);

        let mut denied = decision();
        denied.allowed = false;
        let err = authorize_decision(&request(), &denied, &trust, &mut ReplayCache::new(), 300)
            .unwrap_err();
        assert_eq!(err.code, DenialCode::DeniedByApprover);
    }

    #[test]
    fn webauthn_and_totp_are_not_claimed_until_verified() {
        for method in [PresenceMethod::WebAuthnUv, PresenceMethod::Totp] {
            let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");
            let mut decision = decision();
            decision.approver.presence_method = method;
            let err =
                authorize_decision(&request(), &decision, &trust, &mut ReplayCache::new(), 300)
                    .unwrap_err();
            assert_eq!(err.code, DenialCode::StepUpUnavailable);
            assert!(
                err.remediation
                    .contains("WebAuthn/TOTP verification is not wired")
            );
        }
    }

    #[test]
    fn malformed_request_is_rejected_before_decision() {
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");
        let mut invalid = request();
        invalid.audience.clear();
        let err = authorize_decision(&invalid, &decision(), &trust, &mut ReplayCache::new(), 300)
            .unwrap_err();
        assert_eq!(err.code, DenialCode::InvalidRequest);
    }

    #[test]
    fn durable_replay_survives_reopen_and_prunes_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replay.json");
        let bound = request();
        let approval = decision();
        let trust = Trust::new().allow("oidc:https://sso.fpl.dev#avery", "studio");

        let mut store = FileReplayCache::open(&path).unwrap();
        authorize_decision(&bound, &approval, &trust, &mut store, 300).unwrap();
        assert!(store.is_consumed("req-1", "0123456789abcdef"));
        drop(store);

        let mut reopened = FileReplayCache::open(&path).unwrap();
        let err = authorize_decision(&bound, &approval, &trust, &mut reopened, 300).unwrap_err();
        assert_eq!(err.code, DenialCode::Replay);

        // Entries are pruned at a later nonce/expiry window; the old key is gone.
        let mut later = request();
        later.request_id = "req-2".into();
        later.nonce = "fedcba9876543210".into();
        later.issued_at_ms = 1_100;
        later.expires_at_ms = 2_000;
        let mut later_decision = decision();
        later_decision.request_id = "req-2".into();
        later_decision.nonce = "fedcba9876543210".into();
        later_decision.decided_at_ms = 1_200;
        later_decision.approver.presence_verified_at_ms = 1_200;
        authorize_decision(&later, &later_decision, &trust, &mut reopened, 1_300).unwrap();
        assert!(!reopened.is_consumed("req-1", "0123456789abcdef"));
        assert!(reopened.is_consumed("req-2", "fedcba9876543210"));
    }

    #[test]
    fn corrupt_replay_store_fails_closed() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("replay.json");
        std::fs::write(&path, b"not-json").unwrap();
        assert!(FileReplayCache::open(&path).is_err());
    }
}

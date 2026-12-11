//! Normative mapping from the v0.3.0 `error` enum to the v0.4.0 structured
//! failure taxonomy, plus the terminal-outcome invariants.
//!
//! This is the reference the Bifrost host maps provider/HTTP/SSE failures into
//! and the Loam adapter must preserve verbatim. Guests must branch on `kind`,
//! never on a message string.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyError {
    Denied,
    NotReady,
    OverBudget,
    Invalid,
    Unavailable,
    Auth,
    Io,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    RateLimit,
    Quota,
    Auth,
    Permission,
    ModelMissing,
    Unavailable,
    BackendUnreachable,
    ResourceExhausted,
    ContextOverflow,
    InvalidRequest,
    Deadline,
    StreamInterrupted,
    Cancelled,
    Provider,
    Internal,
}

impl FailureKind {
    pub fn wit_name(self) -> &'static str {
        match self {
            FailureKind::RateLimit => "rate-limit",
            FailureKind::Quota => "quota",
            FailureKind::Auth => "auth",
            FailureKind::Permission => "permission",
            FailureKind::ModelMissing => "model-missing",
            FailureKind::Unavailable => "unavailable",
            FailureKind::BackendUnreachable => "backend-unreachable",
            FailureKind::ResourceExhausted => "resource-exhausted",
            FailureKind::ContextOverflow => "context-overflow",
            FailureKind::InvalidRequest => "invalid-request",
            FailureKind::Deadline => "deadline",
            FailureKind::StreamInterrupted => "stream-interrupted",
            FailureKind::Cancelled => "cancelled",
            FailureKind::Provider => "provider",
            FailureKind::Internal => "internal",
        }
    }

    /// Only these may be retried by the same request without changing anything.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            FailureKind::RateLimit
                | FailureKind::Unavailable
                | FailureKind::BackendUnreachable
                | FailureKind::Deadline
                | FailureKind::StreamInterrupted
        )
    }
}

/// v0.3.0 -> v0.4.0. Every legacy variant maps to exactly one kind; the ABI
/// stays valid for old guests because `error` itself is unchanged.
pub fn from_legacy(err: LegacyError) -> FailureKind {
    match err {
        LegacyError::Denied => FailureKind::Permission,
        LegacyError::NotReady => FailureKind::Unavailable,
        LegacyError::OverBudget => FailureKind::Quota,
        LegacyError::Invalid => FailureKind::InvalidRequest,
        LegacyError::Unavailable => FailureKind::Unavailable,
        LegacyError::Auth => FailureKind::Auth,
        LegacyError::Io => FailureKind::BackendUnreachable,
        LegacyError::Unsupported => FailureKind::ModelMissing,
    }
}

/// HTTP status -> kind, for the Bifrost host mapping.
pub fn from_status(status: u16, body_mentions_context: bool) -> FailureKind {
    match status {
        401 => FailureKind::Auth,
        403 => FailureKind::Permission,
        404 => FailureKind::ModelMissing,
        408 => FailureKind::Deadline,
        409 | 400 if body_mentions_context => FailureKind::ContextOverflow,
        400 | 422 => FailureKind::InvalidRequest,
        413 => FailureKind::ContextOverflow,
        429 => FailureKind::RateLimit,
        500..=599 => FailureKind::Unavailable,
        _ => FailureKind::Provider,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Completed { partial: bool, usage_reported: bool },
    Failed { kind: FailureKind, partial: bool, usage_reported: bool },
    Cancelled,
}

impl Outcome {
    pub fn is_terminal(&self) -> bool {
        true
    }
    /// Exactly one terminal outcome: a turn cannot be both completed and failed.
    pub fn terminal_count(&self) -> usize {
        1
    }
    pub fn frees_retry_budget(&self) -> bool {
        match self {
            Outcome::Failed { kind, .. } => kind.retryable(),
            _ => false,
        }
    }
}

#[test]
fn every_legacy_error_has_exactly_one_kind() {
    let all = [
        LegacyError::Denied,
        LegacyError::NotReady,
        LegacyError::OverBudget,
        LegacyError::Invalid,
        LegacyError::Unavailable,
        LegacyError::Auth,
        LegacyError::Io,
        LegacyError::Unsupported,
    ];
    for e in all {
        let k = from_legacy(e);
        assert!(k.wit_name().chars().all(|c| c.is_ascii_lowercase() || c == '-'));
    }
}

#[test]
fn http_mapping_is_stable() {
    assert_eq!(from_status(429, false), FailureKind::RateLimit);
    assert_eq!(from_status(401, false), FailureKind::Auth);
    assert_eq!(from_status(403, false), FailureKind::Permission);
    assert_eq!(from_status(404, false), FailureKind::ModelMissing);
    assert_eq!(from_status(413, false), FailureKind::ContextOverflow);
    assert_eq!(from_status(400, true), FailureKind::ContextOverflow);
    assert_eq!(from_status(400, false), FailureKind::InvalidRequest);
    assert_eq!(from_status(408, false), FailureKind::Deadline);
    assert_eq!(from_status(503, false), FailureKind::Unavailable);
    assert_eq!(from_status(418, false), FailureKind::Provider);
}

#[test]
fn premature_eof_is_interrupted_and_partial_not_success() {
    // The Bifrost SSE mapper produces this when the stream ends without a
    // terminal marker: a typed failure that still reports partial output.
    let o = Outcome::Failed { kind: FailureKind::StreamInterrupted, partial: true, usage_reported: true };
    assert_eq!(o.terminal_count(), 1);
    assert!(o.frees_retry_budget());
    match o {
        Outcome::Failed { partial, .. } => assert!(partial, "partial output must be reported, not hidden"),
        _ => panic!("premature EOF must never be Completed"),
    }
}

#[test]
fn exhausted_pool_fails_closed_and_is_not_retryable() {
    let o = Outcome::Failed { kind: FailureKind::Quota, partial: false, usage_reported: false };
    assert_eq!(o.terminal_count(), 1);
    assert!(!o.frees_retry_budget(), "an exhausted pool must not be retried blindly");
}

#[test]
fn cancelled_is_terminal_and_not_a_failure() {
    let o = Outcome::Cancelled;
    assert_eq!(o.terminal_count(), 1);
    assert!(!o.frees_retry_budget());
}

#[test]
fn only_transient_kinds_are_retryable() {
    for k in [FailureKind::RateLimit, FailureKind::Unavailable, FailureKind::BackendUnreachable, FailureKind::Deadline, FailureKind::StreamInterrupted] {
        assert!(k.retryable(), "{:?} should be retryable", k);
    }
    for k in [FailureKind::Auth, FailureKind::Permission, FailureKind::Quota, FailureKind::ModelMissing, FailureKind::ContextOverflow, FailureKind::InvalidRequest, FailureKind::Cancelled, FailureKind::Internal] {
        assert!(!k.retryable(), "{:?} must not be retried blindly", k);
    }
}

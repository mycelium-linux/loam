//! Native Loam host ownership for bound consent requests and decisions.
//!
//! Pure portable interfaces stay in Soil. This crate owns the Rust host
//! validation/replay implementation: exact request binding, expiry, single-use
//! nonce, canonical approver grant/revocation seam, human-presence approval,
//! agent/self-approval rejection, actionable denial remediation, and a durable
//! replay journal.
//!
//! WebAuthn/TOTP variants are represented but rejected until the fpl-auth
//! relying-party verifier is wired. No credential, OTP code or assertion is
//! accepted or forwarded.

use serde::{Deserialize, Serialize};

pub mod bound;
pub mod geode_handoff;

/// The effect class carried by a consent request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Read,
    Write,
    External,
    Destructive,
}

/// The requested/approved lifetime of a consent decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Once,
    Session,
    Persistent,
    Until(u64),
}

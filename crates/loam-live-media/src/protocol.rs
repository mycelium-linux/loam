use std::fmt;

use serde::{Deserialize, Serialize};

pub const SOIL_LIVE_MEDIA_CONTRACT: &str = "soil:live-media/control@0.1.0";
pub const MAX_STREAMS: usize = 16;
pub const MAX_TEXT: usize = 256;
pub const MAX_TTL_SECS: u64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    Denied,
    Invalid,
    Unavailable,
    Io,
    Conflict,
    StaleEpoch,
    NotFound,
    Unsupported,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
            Self::Io => "io",
            Self::Conflict => "conflict",
            Self::StaleEpoch => "stale-epoch",
            Self::NotFound => "not-found",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct LiveMediaError {
    pub code: ErrorCode,
    pub message: String,
}

impl LiveMediaError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, message)
    }

    pub fn stale_epoch(expected: u64, current: u64) -> Self {
        Self::new(
            ErrorCode::StaleEpoch,
            format!("stale epoch: expected {expected}, current {current}"),
        )
    }
}

impl From<std::io::Error> for LiveMediaError {
    fn from(error: std::io::Error) -> Self {
        Self::new(ErrorCode::Io, error.to_string())
    }
}

impl From<anyhow::Error> for LiveMediaError {
    fn from(error: anyhow::Error) -> Self {
        Self::new(ErrorCode::Io, format!("{error:#}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRequest {
    pub stream_id: String,
    pub source_id: String,
    pub display_name: String,
    pub zone: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    #[serde(default = "default_ttl_secs")]
    pub ttl_secs: u64,
}

const fn default_ttl_secs() -> u64 {
    240
}

impl StartRequest {
    pub fn validate(&self) -> Result<(), LiveMediaError> {
        slug("stream_id", &self.stream_id)?;
        slug("source_id", &self.source_id)?;
        slug("zone", &self.zone)?;
        text("display_name", &self.display_name)?;
        if !(320..=3840).contains(&self.width) || !(180..=2160).contains(&self.height) {
            return Err(LiveMediaError::invalid("video geometry is out of bounds"));
        }
        if !(1..=60).contains(&self.fps) {
            return Err(LiveMediaError::invalid("fps must be 1..=60"));
        }
        if !(250..=200_000).contains(&self.bitrate_kbps) {
            return Err(LiveMediaError::invalid("bitrate_kbps is out of bounds"));
        }
        if self.ttl_secs == 0 || self.ttl_secs > MAX_TTL_SECS {
            return Err(LiveMediaError::invalid("ttl_secs must be 1..=300"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionView {
    pub session_id: String,
    pub epoch: u64,
    pub state: String,
    pub node_id: String,
    pub stream_id: String,
    pub source_id: String,
    pub media_endpoint: String,
    pub control_endpoint: String,
    pub descriptor_json: String,
    pub lease_expires_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
    pub session_id: String,
    pub epoch: u64,
    pub media_endpoint: String,
    pub descriptor_json: String,
    pub affinity: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discovery {
    pub selected: Option<SessionView>,
    pub candidates: Vec<SessionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EpochRequest {
    pub session_id: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverRequest {
    pub name: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthRequest {
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeRequest {
    #[serde(default = "default_probe_width")]
    pub width: u32,
    #[serde(default = "default_probe_height")]
    pub height: u32,
    #[serde(default = "default_probe_fps")]
    pub fps: u32,
    #[serde(default = "default_probe_frames")]
    pub frames: u32,
}

const fn default_probe_width() -> u32 {
    1280
}
const fn default_probe_height() -> u32 {
    720
}
const fn default_probe_fps() -> u32 {
    30
}
const fn default_probe_frames() -> u32 {
    90
}

impl ProbeRequest {
    pub fn validate(&self) -> Result<(), LiveMediaError> {
        if !(320..=1920).contains(&self.width)
            || !(180..=1080).contains(&self.height)
            || !(1..=60).contains(&self.fps)
            || !(1..=600).contains(&self.frames)
        {
            return Err(LiveMediaError::invalid(
                "latency probe geometry is out of bounds",
            ));
        }
        Ok(())
    }
}

pub(crate) fn slug(field: &str, value: &str) -> Result<(), LiveMediaError> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(LiveMediaError::invalid(format!(
            "{field} must be a lowercase slug"
        )));
    }
    Ok(())
}

pub(crate) fn text(field: &str, value: &str) -> Result<(), LiveMediaError> {
    if value.is_empty() || value.len() > MAX_TEXT || value.chars().any(char::is_control) {
        return Err(LiveMediaError::invalid(format!("{field} is invalid")));
    }
    Ok(())
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

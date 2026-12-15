//! Typed hardware requirements in a Spore's `[placement]` table.
//!
//! This module is deliberately only the *request* side. It says what a Spore
//! needs; it does not discover hardware, hold a lease, grant authority, or pick
//! a host. Mycelium already owns observation and signed grants, and Loam
//! already owns the package manifest. Keeping the request typed here is what
//! lets a host compare those facts without parsing ad-hoc strings.
//!
//! The important separations:
//!
//! * being observed is not being authorized;
//! * a signed grant is not owner consent;
//! * a lease is not a grant;
//! * a fresh observation is not a permanent one;
//! * a device class is not a resource instance.
//!
//! A requirement is a hard constraint, never a preference. An unknown or
//! absent fact fails closed.

use serde::{Deserialize, Serialize};

/// One hardware requirement a Spore cannot run without.
///
/// The tagged form is intentional: `requires = ["camera"]` remains the legacy
/// free-form declaration, while `[[placement.hardware]]` is the typed form a
/// host can evaluate. A typed requirement never widens a grant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HardwareRequirement {
    /// A GPU with an optional backend and minimum device memory.
    Gpu {
        #[serde(default)]
        backend: Option<GpuBackend>,
        #[serde(default)]
        min_memory_bytes: Option<u64>,
    },
    /// An audio endpoint. ADC is capture; DAC is playback; duplex is both.
    Audio {
        direction: AudioDirection,
        #[serde(default)]
        channels: Option<u16>,
        #[serde(default)]
        min_sample_rate_hz: Option<u32>,
        #[serde(default)]
        max_sample_rate_hz: Option<u32>,
    },
    /// A BLE GATT accessory, named by service and optional characteristic.
    ///
    /// This is a *requirement*, not a radio lease claim. The host still takes
    /// the existing per-device `soil:ble` lease before a Spore can connect.
    Ble {
        service: String,
        #[serde(default)]
        characteristic: Option<String>,
        #[serde(default)]
        access: Option<BleAccess>,
    },
    /// A USB interface function, not a raw device node.
    Usb {
        class: u8,
        #[serde(default)]
        subclass: Option<u8>,
        #[serde(default)]
        protocol: Option<u8>,
    },
    /// A presentation surface with minimum logical extents.
    Display {
        surface: DisplaySurface,
        #[serde(default)]
        min_width: Option<u32>,
        #[serde(default)]
        min_height: Option<u32>,
        #[serde(default)]
        min_scale: Option<f32>,
    },
    /// A network path. `isochrone` means bounded jitter/latency matters, not
    /// that the transport is a specific vendor or link.
    Network {
        transport: NetworkTransport,
        #[serde(default)]
        isochrone: bool,
        #[serde(default)]
        max_latency_ms: Option<u32>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuBackend {
    Metal,
    Cuda,
    Rocm,
    Vulkan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioDirection {
    /// ADC path: microphone, line in, or other capture endpoint.
    Capture,
    /// DAC path: speaker, headphones, or other playback endpoint.
    Playback,
    /// Both directions on one endpoint.
    Duplex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BleAccess {
    /// The accessory must be present; no characteristic access is required.
    Present,
    Read,
    Write,
    Notify,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplaySurface {
    Canvas,
    Web,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkTransport {
    Wifi,
    Ethernet,
    Isochrone,
}

impl HardwareRequirement {
    /// The stable resource kind used by observation catalogs and grant
    /// selectors. This is a label, not authority.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Gpu { .. } => "gpu",
            Self::Audio { .. } => "audio",
            Self::Ble { .. } => "ble",
            Self::Usb { .. } => "usb",
            Self::Display { .. } => "display",
            Self::Network { .. } => "network",
        }
    }

    /// Validate the request itself. This does not check that any hardware is
    /// present, authorized, consented, or leased.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Gpu {
                min_memory_bytes, ..
            } => {
                if *min_memory_bytes == Some(0) {
                    return Err("placement.hardware.gpu.min_memory_bytes must be > 0".into());
                }
            }
            Self::Audio {
                direction,
                channels,
                min_sample_rate_hz,
                max_sample_rate_hz,
            } => {
                let _ = direction;
                if let Some(channels) = channels
                    && !(1..=64).contains(channels)
                {
                    return Err("placement.hardware.audio.channels must be 1..=64".into());
                }
                for (name, value) in [
                    ("min_sample_rate_hz", min_sample_rate_hz),
                    ("max_sample_rate_hz", max_sample_rate_hz),
                ] {
                    if let Some(value) = value
                        && !(1..=384_000).contains(value)
                    {
                        return Err(format!(
                            "placement.hardware.audio.{name} must be 1..=384000"
                        ));
                    }
                }
                if let (Some(min), Some(max)) = (min_sample_rate_hz, max_sample_rate_hz)
                    && min > max
                {
                    return Err(
                        "placement.hardware.audio.min_sample_rate_hz must be <= max_sample_rate_hz"
                            .into(),
                    );
                }
            }
            Self::Ble {
                service,
                characteristic,
                ..
            } => {
                if !uuid(service) {
                    return Err(
                        "placement.hardware.ble.service must be a 16/32/128-bit UUID".into(),
                    );
                }
                if let Some(characteristic) = characteristic
                    && !uuid(characteristic)
                {
                    return Err(
                        "placement.hardware.ble.characteristic must be a 16/32/128-bit UUID".into(),
                    );
                }
            }
            Self::Usb { .. } => {}
            Self::Display {
                surface,
                min_width,
                min_height,
                min_scale,
            } => {
                let _ = surface;
                for (name, value) in [("min_width", min_width), ("min_height", min_height)] {
                    if let Some(value) = value
                        && !(1..=16_384).contains(value)
                    {
                        return Err(format!(
                            "placement.hardware.display.{name} must be 1..=16384"
                        ));
                    }
                }
                if let Some(scale) = min_scale
                    && (!scale.is_finite() || !(0.0..=16.0).contains(scale) || *scale == 0.0)
                {
                    return Err("placement.hardware.display.min_scale must be > 0 and <= 16".into());
                }
            }
            Self::Network {
                transport,
                isochrone,
                max_latency_ms,
            } => {
                let _ = (transport, isochrone);
                if let Some(latency) = max_latency_ms
                    && !(1..=60_000).contains(latency)
                {
                    return Err(
                        "placement.hardware.network.max_latency_ms must be 1..=60000".into(),
                    );
                }
            }
        }
        Ok(())
    }
}

fn uuid(value: &str) -> bool {
    let compact = value.replace('-', "");
    (compact.len() == 4 || compact.len() == 8 || compact.len() == 32)
        && compact.bytes().all(|byte| byte.is_ascii_hexdigit())
}

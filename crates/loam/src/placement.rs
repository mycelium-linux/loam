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
use std::collections::{BTreeMap, BTreeSet};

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

/// The native inventory shape published by `mycelium resources --json`.
///
/// This is the same bounded observation document the fleet already uses; the
/// profile planner does not create a second inventory or probe hardware itself.
/// It joins that document with a package's typed requirements and a service
/// profile policy. Missing or stale facts fail closed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeInventory {
    #[serde(default = "inventory_schema")]
    pub schema_version: u32,
    #[serde(default)]
    pub observations: Vec<NativeResource>,
}

const INVENTORY_SCHEMA: u32 = 1;

fn inventory_schema() -> u32 {
    INVENTORY_SCHEMA
}

impl Default for NativeInventory {
    fn default() -> Self {
        Self {
            schema_version: INVENTORY_SCHEMA,
            observations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeResource {
    pub resource_id: String,
    pub observed_at: u64,
    pub expires_at: u64,
    #[serde(default)]
    pub confidence: String,
    #[serde(default)]
    pub provenance: NativeProvenance,
    pub value: NativeResourceValue,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeProvenance {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub observer: String,
    #[serde(default)]
    pub source_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NativeResourceValue {
    #[serde(default)]
    pub label: String,
    pub kind: String,
    /// Kind-specific facts. GPU memory/backends are the only fields this
    /// planner interprets directly; other constraints are matched as typed
    /// attribute facts and an absent fact is a refusal, not a guess.
    #[serde(default)]
    pub profile: serde_json::Value,
}

impl NativeInventory {
    /// Reject a malformed or unbounded document before any policy runs.
    pub fn validate(&self, now: u64) -> Result<(), String> {
        if self.schema_version != INVENTORY_SCHEMA {
            return Err(format!(
                "unsupported native inventory schema {}",
                self.schema_version
            ));
        }
        if self.observations.len() > 4096 {
            return Err("native inventory exceeds 4096 observations".into());
        }
        let mut seen = BTreeSet::new();
        for resource in &self.observations {
            if resource.resource_id.is_empty()
                || resource.resource_id.len() > 256
                || !seen.insert(resource.resource_id.clone())
            {
                return Err(
                    "native inventory has an empty, oversized or duplicate resource id".into(),
                );
            }
            if resource.observed_at > now {
                return Err(format!(
                    "native resource {} is observed in the future",
                    resource.resource_id
                ));
            }
            if resource.expires_at <= resource.observed_at {
                return Err(format!(
                    "native resource {} has an invalid validity window",
                    resource.resource_id
                ));
            }
            if resource.value.kind.is_empty() || resource.value.kind.len() > 64 {
                return Err("native resource kind is empty or oversized".into());
            }
        }
        Ok(())
    }

    pub fn fresh_at(&self, now: u64) -> impl Iterator<Item = &NativeResource> {
        self.observations
            .iter()
            .filter(move |resource| resource.observed_at <= now && now < resource.expires_at)
    }
}

impl NativeResource {
    pub fn fresh_at(&self, now: u64) -> bool {
        self.observed_at <= now && now < self.expires_at
    }

    fn profile_u64(&self, key: &str) -> Option<u64> {
        self.value
            .profile
            .get(key)
            .and_then(serde_json::Value::as_u64)
    }

    fn profile_str(&self, key: &str) -> Option<&str> {
        self.value
            .profile
            .get(key)
            .and_then(serde_json::Value::as_str)
    }

    fn profile_strings(&self, key: &str) -> Vec<&str> {
        self.value
            .profile
            .get(key)
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// One service profile a host may run. The profile id and patch value are the
/// stable handle the existing `loam:image/handler` safe-point uses; this type
/// does not add a second activation channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileSpec {
    pub id: String,
    /// Stable value read by the service's existing live-image handler.
    pub patch_value: u32,
    #[serde(default)]
    pub requirements: Vec<HardwareRequirement>,
    #[serde(default)]
    pub attributes: BTreeMap<String, String>,
}

/// A service-owned ordered list of profiles. The first eligible profile is the
/// desired one; order is policy, not a scheduler preference.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfilePolicy {
    pub service: String,
    pub profiles: Vec<ProfileSpec>,
}

impl ProfilePolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.service.trim().is_empty() || self.service.len() > 128 {
            return Err("profile policy service must be 1..=128 bytes".into());
        }
        if self.profiles.is_empty() || self.profiles.len() > 32 {
            return Err("profile policy must contain 1..=32 profiles".into());
        }
        let mut ids = BTreeSet::new();
        let mut values = BTreeSet::new();
        for profile in &self.profiles {
            if profile.id.trim().is_empty() || profile.id.len() > 128 {
                return Err("profile id must be 1..=128 bytes".into());
            }
            if !ids.insert(profile.id.clone()) {
                return Err(format!("duplicate profile id {:?}", profile.id));
            }
            if profile.patch_value > MAX_PROFILE_PATCH_VALUE {
                return Err(format!(
                    "profile {:?} patch_value exceeds {MAX_PROFILE_PATCH_VALUE}",
                    profile.id
                ));
            }
            if !values.insert(profile.patch_value) {
                return Err(format!(
                    "profile patch_value {} is used by more than one profile",
                    profile.patch_value
                ));
            }
            if profile.requirements.is_empty() {
                return Err(format!(
                    "profile {:?} has no hardware requirements",
                    profile.id
                ));
            }
            for requirement in &profile.requirements {
                requirement.validate()?;
            }
        }
        Ok(())
    }

    /// Generate observed and desired profiles from one native inventory.
    ///
    /// This is a pure, deterministic policy join. It never starts a service,
    /// claims a lease, or chooses a host; the caller remains the existing
    /// service/lease owner.
    pub fn plan(&self, inventory: &NativeInventory, now: u64) -> Result<ProfilePlan, String> {
        self.validate()?;
        inventory.validate(now)?;
        let mut observed = Vec::new();
        let mut refusals = Vec::new();
        let mut desired = None;
        for profile in &self.profiles {
            match match_profile(profile, inventory, now) {
                Ok(Some(selected)) => {
                    let snapshot = ObservedProfile {
                        profile_id: profile.id.clone(),
                        patch_value: profile.patch_value,
                        resource_id: selected.resource_id.clone(),
                        backend: selected.backend,
                        memory_bytes: selected.total_memory_bytes,
                        observed_at: selected.observed_at,
                        expires_at: selected.expires_at,
                    };
                    if desired.is_none() {
                        desired = Some(DesiredProfile {
                            service: self.service.clone(),
                            profile_id: profile.id.clone(),
                            patch_value: profile.patch_value,
                            node: selected.observer.clone(),
                            resource_id: selected.resource_id,
                            backend: selected.backend,
                            memory_bytes: selected.required_memory_bytes,
                            observed_at: selected.observed_at,
                            expires_at: selected.expires_at,
                            attributes: profile.attributes.clone(),
                        });
                    }
                    observed.push(snapshot);
                }
                Ok(None) => refusals.push(ProfileRefusal {
                    profile_id: profile.id.clone(),
                    reason: "no fresh native resource satisfies the requirements".into(),
                }),
                Err(reason) => refusals.push(ProfileRefusal {
                    profile_id: profile.id.clone(),
                    reason,
                }),
            }
        }
        let node = desired
            .as_ref()
            .map(|profile| profile.node.clone())
            .or_else(|| {
                inventory
                    .observations
                    .first()
                    .map(|resource| resource.provenance.observer.clone())
            })
            .unwrap_or_default();
        Ok(ProfilePlan {
            service: self.service.clone(),
            node,
            observed,
            desired,
            refusals,
        })
    }
}

const MAX_PROFILE_PATCH_VALUE: u32 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedProfile {
    pub profile_id: String,
    pub patch_value: u32,
    pub resource_id: String,
    pub backend: Option<GpuBackend>,
    pub memory_bytes: Option<u64>,
    pub observed_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredProfile {
    pub service: String,
    pub profile_id: String,
    pub patch_value: u32,
    pub node: String,
    pub resource_id: String,
    pub backend: Option<GpuBackend>,
    pub memory_bytes: Option<u64>,
    pub observed_at: u64,
    pub expires_at: u64,
    pub attributes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRefusal {
    pub profile_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePlan {
    pub service: String,
    pub node: String,
    pub observed: Vec<ObservedProfile>,
    pub desired: Option<DesiredProfile>,
    pub refusals: Vec<ProfileRefusal>,
}

impl ProfilePlan {
    /// Re-check the selected profile against a fresh inventory immediately
    /// before mutation. This is the native memory/backend gate; a stale or
    /// changed observation is refused rather than applied.
    pub fn validate_desired(&self, inventory: &NativeInventory, now: u64) -> Result<(), String> {
        let desired = self
            .desired
            .as_ref()
            .ok_or("profile plan has no desired profile")?;
        let resource = inventory
            .observations
            .iter()
            .find(|resource| resource.resource_id == desired.resource_id)
            .ok_or_else(|| format!("desired resource {} is absent", desired.resource_id))?;
        if !resource.fresh_at(now) {
            return Err(format!("desired resource {} is stale", desired.resource_id));
        }
        if resource.value.kind != "gpu" && desired.backend.is_some() {
            return Err("a GPU backend was selected without a GPU resource".into());
        }
        let profile = &resource.value.profile;
        if let Some(backend) = desired.backend {
            let advertised = resource.profile_strings("backends");
            if !advertised
                .iter()
                .any(|value| *value == backend_name(backend))
            {
                return Err(format!(
                    "resource {} no longer advertises backend {}",
                    desired.resource_id,
                    backend_name(backend)
                ));
            }
        }
        if let Some(required) = desired.memory_bytes {
            let actual = profile
                .get("memory_total_bytes")
                .and_then(serde_json::Value::as_u64);
            match actual {
                Some(actual) if actual >= required => {}
                Some(actual) => {
                    return Err(format!(
                        "resource {} memory {actual} is below {required}",
                        desired.resource_id
                    ));
                }
                None => {
                    return Err(format!(
                        "resource {} does not report memory_total_bytes",
                        desired.resource_id
                    ));
                }
            }
        }
        Ok(())
    }

    /// Drain the existing service, then apply through the existing durable
    /// live-patch activation store. A failed drain leaves the activation head
    /// untouched; CAS and rollback remain owned by that store.
    #[cfg(feature = "wasi")]
    #[allow(clippy::too_many_arguments)]
    pub fn activate_after_drain<D: ProfileDrainer>(
        &self,
        inventory: &NativeInventory,
        now: u64,
        drain: &mut D,
        store: &mut crate::live_activation::ActivationStore,
        spore: &str,
        base_digest: &str,
        module_sha256: &str,
        actor: &str,
    ) -> Result<crate::live_activation::ActivationView, String> {
        self.validate_desired(inventory, now)?;
        let desired = self
            .desired
            .as_ref()
            .ok_or("profile plan has no desired profile")?;
        drain
            .drain(&self.service)
            .map_err(|error| format!("drain refused activation: {error}"))?;
        let (_, view) = store
            .activate(
                spore,
                base_digest,
                module_sha256,
                actor,
                Some(desired.patch_value),
            )
            .map_err(|error| error.to_string())?;
        Ok(view)
    }

    #[cfg(feature = "wasi")]
    pub fn rollback(
        &self,
        store: &mut crate::live_activation::ActivationStore,
        spore: &str,
        base_digest: &str,
        module_sha256: &str,
        actor: &str,
    ) -> Result<crate::live_activation::ActivationView, String> {
        store
            .rollback(spore, base_digest, module_sha256, actor)
            .map(|(_, view)| view)
            .map_err(|error| error.to_string())
    }
}

/// The existing service supervisor implements this; the planner does not own
/// service processes and does not add a scheduler.
pub trait ProfileDrainer {
    fn drain(&mut self, service: &str) -> Result<(), String>;
}

struct SelectedResource {
    resource_id: String,
    observer: String,
    backend: Option<GpuBackend>,
    required_memory_bytes: Option<u64>,
    total_memory_bytes: Option<u64>,
    observed_at: u64,
    expires_at: u64,
}

fn backend_name(backend: GpuBackend) -> &'static str {
    match backend {
        GpuBackend::Metal => "metal",
        GpuBackend::Cuda => "cuda",
        GpuBackend::Rocm => "rocm",
        GpuBackend::Vulkan => "vulkan",
    }
}

fn match_profile(
    profile: &ProfileSpec,
    inventory: &NativeInventory,
    now: u64,
) -> Result<Option<SelectedResource>, String> {
    let mut selected: Option<&NativeResource> = None;
    let mut selected_gpu: Option<&NativeResource> = None;
    let mut requested_backend = None;
    let mut required_memory = None;
    for requirement in &profile.requirements {
        let mut matching = inventory
            .fresh_at(now)
            .filter(|resource| requirement.matches(resource, now));
        let first = matching.next().ok_or_else(|| {
            format!(
                "profile {:?} requires {} but no fresh native resource matches",
                profile.id,
                requirement.kind()
            )
        })?;
        if selected.is_none() {
            selected = Some(first);
        }
        if let HardwareRequirement::Gpu {
            backend,
            min_memory_bytes,
        } = requirement
        {
            let best = std::iter::once(first)
                .chain(matching)
                .max_by_key(|resource| resource.profile_u64("memory_total_bytes").unwrap_or(0))
                .unwrap_or(first);
            selected_gpu = Some(best);
            requested_backend = *backend;
            required_memory = *min_memory_bytes;
        }
    }
    let Some(resource) = selected_gpu.or(selected) else {
        return Err(format!("profile {:?} has no matching resource", profile.id));
    };
    let backend = if resource.value.kind == "gpu" {
        requested_backend.or_else(|| {
            resource
                .profile_strings("backends")
                .first()
                .and_then(|name| parse_backend(name))
        })
    } else {
        None
    };
    Ok(Some(SelectedResource {
        resource_id: resource.resource_id.clone(),
        observer: resource.provenance.observer.clone(),
        backend,
        required_memory_bytes: required_memory,
        total_memory_bytes: resource.profile_u64("memory_total_bytes"),
        observed_at: resource.observed_at,
        expires_at: resource.expires_at,
    }))
}

fn parse_backend(value: &str) -> Option<GpuBackend> {
    match value {
        "metal" => Some(GpuBackend::Metal),
        "cuda" => Some(GpuBackend::Cuda),
        "rocm" => Some(GpuBackend::Rocm),
        "vulkan" => Some(GpuBackend::Vulkan),
        _ => None,
    }
}

fn profile_number(resource: &NativeResource, key: &str) -> Option<f64> {
    resource
        .value
        .profile
        .get(key)
        .and_then(serde_json::Value::as_f64)
}

impl HardwareRequirement {
    /// Native eligibility against one fresh inventory observation. The result
    /// is a fact match, not authority: grants, consent and leases remain
    /// separate owners.
    pub fn matches(&self, resource: &NativeResource, now: u64) -> bool {
        if !resource.fresh_at(now) || resource.value.kind != self.kind() {
            return false;
        }
        match self {
            Self::Gpu {
                backend,
                min_memory_bytes,
            } => {
                if let Some(backend) = backend {
                    let advertised = resource.profile_strings("backends");
                    if !advertised
                        .iter()
                        .any(|value| *value == backend_name(*backend))
                    {
                        return false;
                    }
                }
                if let Some(min) = min_memory_bytes {
                    let Some(actual) = resource.profile_u64("memory_total_bytes") else {
                        return false;
                    };
                    if actual < *min {
                        return false;
                    }
                }
                true
            }
            Self::Audio {
                direction,
                channels,
                min_sample_rate_hz,
                max_sample_rate_hz,
            } => {
                let direction = match direction {
                    AudioDirection::Capture => "capture",
                    AudioDirection::Playback => "playback",
                    AudioDirection::Duplex => "duplex",
                };
                if resource.profile_str("direction") != Some(direction) {
                    return false;
                }
                for (key, expected) in [
                    ("channels", channels.map(u64::from)),
                    ("min_sample_rate_hz", min_sample_rate_hz.map(u64::from)),
                    ("max_sample_rate_hz", max_sample_rate_hz.map(u64::from)),
                ] {
                    if let Some(expected) = expected {
                        let Some(actual) = resource.profile_u64(key) else {
                            return false;
                        };
                        if actual < expected {
                            return false;
                        }
                    }
                }
                true
            }
            Self::Ble {
                service,
                characteristic,
                access,
            } => {
                if resource.profile_str("service") != Some(service.as_str()) {
                    return false;
                }
                if let Some(characteristic) = characteristic
                    && resource.profile_str("characteristic") != Some(characteristic.as_str())
                {
                    return false;
                }
                if let Some(access) = access {
                    let expected = match access {
                        BleAccess::Present => "present",
                        BleAccess::Read => "read",
                        BleAccess::Write => "write",
                        BleAccess::Notify => "notify",
                        BleAccess::ReadWrite => "read_write",
                    };
                    if resource.profile_str("access") != Some(expected) {
                        return false;
                    }
                }
                true
            }
            Self::Usb {
                class,
                subclass,
                protocol,
            } => {
                if resource.profile_u64("class") != Some(u64::from(*class)) {
                    return false;
                }
                for (key, expected) in [
                    ("subclass", subclass.map(u64::from)),
                    ("protocol", protocol.map(u64::from)),
                ] {
                    if let Some(expected) = expected
                        && resource.profile_u64(key) != Some(expected)
                    {
                        return false;
                    }
                }
                true
            }
            Self::Display {
                surface,
                min_width,
                min_height,
                min_scale,
            } => {
                let surface = match surface {
                    DisplaySurface::Canvas => "canvas",
                    DisplaySurface::Web => "web",
                    DisplaySurface::Native => "native",
                };
                if resource.profile_str("surface") != Some(surface) {
                    return false;
                }
                for (key, expected) in [
                    ("width", min_width.map(u64::from)),
                    ("height", min_height.map(u64::from)),
                ] {
                    if let Some(expected) = expected {
                        let Some(actual) = resource.profile_u64(key) else {
                            return false;
                        };
                        if actual < expected {
                            return false;
                        }
                    }
                }
                if let Some(expected) = min_scale {
                    let Some(actual) = profile_number(resource, "scale") else {
                        return false;
                    };
                    if actual < f64::from(*expected) {
                        return false;
                    }
                }
                true
            }
            Self::Network {
                transport,
                isochrone,
                max_latency_ms,
            } => {
                let transport = match transport {
                    NetworkTransport::Wifi => "wifi",
                    NetworkTransport::Ethernet => "ethernet",
                    NetworkTransport::Isochrone => "isochrone",
                };
                if resource.profile_str("transport") != Some(transport) {
                    return false;
                }
                if *isochrone && resource.profile_u64("isochrone") != Some(1) {
                    return false;
                }
                if let Some(max) = max_latency_ms {
                    let Some(actual) = resource.profile_u64("latency_ms") else {
                        return false;
                    };
                    if actual > u64::from(*max) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

fn uuid(value: &str) -> bool {
    let compact = value.replace('-', "");
    (compact.len() == 4 || compact.len() == 8 || compact.len() == 32)
        && compact.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use serde_json::json;

    fn resource(id: &str, backend: &str, memory: Option<u64>, now: u64) -> NativeResource {
        NativeResource {
            resource_id: id.into(),
            observed_at: now.saturating_sub(10),
            expires_at: now + 60,
            confidence: "derived".into(),
            provenance: NativeProvenance {
                provider: "mycelium".into(),
                observer: "node.test".into(),
                source_id: None,
            },
            value: NativeResourceValue {
                label: "Test GPU".into(),
                kind: "gpu".into(),
                profile: json!({
                    "backends": [backend],
                    "memory_total_bytes": memory,
                }),
            },
        }
    }

    fn inventory(resources: Vec<NativeResource>) -> NativeInventory {
        NativeInventory {
            schema_version: 1,
            observations: resources,
        }
    }

    fn policy(values: &[(&str, u32, Option<u64>)]) -> ProfilePolicy {
        ProfilePolicy {
            service: "umie".into(),
            profiles: values
                .iter()
                .map(|(id, patch_value, memory)| ProfileSpec {
                    id: (*id).into(),
                    patch_value: *patch_value,
                    requirements: vec![HardwareRequirement::Gpu {
                        backend: Some(GpuBackend::Cuda),
                        min_memory_bytes: *memory,
                    }],
                    attributes: BTreeMap::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn native_inventory_parses_the_mycelium_resource_shape() {
        let inventory: NativeInventory = serde_json::from_value(json!({
            "schema_version": 1,
            "observations": [{
                "resource_id": "gpu/059d211c7cf59b397372793a",
                "observed_at": 90,
                "expires_at": 200,
                "confidence": "derived",
                "provenance": {
                    "provider": "mycelium",
                    "observer": "2fd5bf85",
                    "source_id": "hw:059d211c7cf59b397372793a"
                },
                "value": {
                    "label": "Apple M1 Max",
                    "kind": "gpu",
                    "profile": {
                        "vendor": "sppci_vendor_Apple",
                        "model": "Apple M1 Max",
                        "backends": ["metal"],
                        "capabilities": ["graphics", "metal"],
                        "memory_total_bytes": null
                    }
                }
            }]
        }))
        .unwrap();
        assert_eq!(inventory.observations[0].value.kind, "gpu");
        assert_eq!(
            inventory.observations[0].profile_strings("backends"),
            vec!["metal"]
        );
        assert_eq!(
            inventory.observations[0].profile_u64("memory_total_bytes"),
            None
        );
    }

    #[test]
    fn policy_selects_the_first_eligible_profile_and_reports_observed_matches() {
        let now = 100;
        let inventory = inventory(vec![
            resource("gpu/small", "cuda", Some(4 * 1024 * 1024 * 1024), now),
            resource("gpu/large", "cuda", Some(8 * 1024 * 1024 * 1024), now),
        ]);
        let policy = policy(&[
            ("small", 4, Some(4 * 1024 * 1024 * 1024)),
            ("large", 8, Some(8 * 1024 * 1024 * 1024)),
            ("too-large", 9, Some(16 * 1024 * 1024 * 1024)),
        ]);
        let plan = policy.plan(&inventory, now).unwrap();
        assert_eq!(plan.desired.as_ref().unwrap().profile_id, "small");
        assert_eq!(plan.desired.as_ref().unwrap().patch_value, 4);
        assert_eq!(plan.observed.len(), 2);
        assert_eq!(plan.observed[1].memory_bytes, Some(8 * 1024 * 1024 * 1024));
        assert_eq!(plan.refusals.len(), 1);
    }

    #[test]
    fn unknown_memory_and_stale_inventory_fail_closed() {
        let now = 100;
        let unknown = inventory(vec![resource("gpu/unknown", "cuda", None, now)]);
        let plan = policy(&[("needs-memory", 7, Some(4 * 1024 * 1024 * 1024))])
            .plan(&unknown, now)
            .unwrap();
        assert!(plan.desired.is_none());
        assert_eq!(plan.refusals[0].profile_id, "needs-memory");

        let stale = inventory(vec![NativeResource {
            resource_id: "gpu/stale".into(),
            observed_at: now - 100,
            expires_at: now,
            ..resource("gpu/stale", "cuda", Some(8 * 1024 * 1024 * 1024), now)
        }]);
        let plan = policy(&[("stale", 8, Some(4 * 1024 * 1024 * 1024))])
            .plan(&stale, now)
            .unwrap();
        assert!(plan.desired.is_none());
    }

    #[test]
    fn native_gate_rechecks_memory_and_backend_before_mutation() {
        let now = 100;
        let baseline = inventory(vec![resource(
            "gpu/a",
            "cuda",
            Some(8 * 1024 * 1024 * 1024),
            now,
        )]);
        let plan = policy(&[("large", 8, Some(8 * 1024 * 1024 * 1024))])
            .plan(&baseline, now)
            .unwrap();
        assert!(plan.validate_desired(&baseline, now).is_ok());

        let changed = inventory(vec![resource(
            "gpu/a",
            "cuda",
            Some(4 * 1024 * 1024 * 1024),
            now,
        )]);
        assert!(plan.validate_desired(&changed, now).is_err());
        let changed_backend = inventory(vec![resource(
            "gpu/a",
            "metal",
            Some(8 * 1024 * 1024 * 1024),
            now,
        )]);
        assert!(plan.validate_desired(&changed_backend, now).is_err());
        let expired = inventory(vec![NativeResource {
            expires_at: now,
            ..resource("gpu/a", "cuda", Some(8 * 1024 * 1024 * 1024), now)
        }]);
        assert!(plan.validate_desired(&expired, now).is_err());
    }

    #[test]
    fn a_profile_policy_rejects_duplicate_patch_values_and_unknown_fields() {
        let duplicate = ProfilePolicy {
            service: "umie".into(),
            profiles: vec![
                ProfileSpec {
                    id: "a".into(),
                    patch_value: 7,
                    requirements: Vec::new(),
                    attributes: BTreeMap::new(),
                },
                ProfileSpec {
                    id: "b".into(),
                    patch_value: 7,
                    requirements: Vec::new(),
                    attributes: BTreeMap::new(),
                },
            ],
        };
        assert!(duplicate.validate().is_err());
        assert!(
            serde_json::from_str::<ProfileSpec>(
                r#"{"id":"a","patch_value":1,"requirements":[],"attributes":{},"extra":true}"#
            )
            .is_err()
        );
    }

    #[cfg(all(feature = "wasi", feature = "vfs"))]
    struct FakeDrain {
        fail: bool,
        calls: usize,
    }

    #[cfg(all(feature = "wasi", feature = "vfs"))]
    impl ProfileDrainer for FakeDrain {
        fn drain(&mut self, service: &str) -> Result<(), String> {
            assert_eq!(service, "umie");
            self.calls += 1;
            if self.fail {
                Err("backpressure".into())
            } else {
                Ok(())
            }
        }
    }

    #[cfg(all(feature = "wasi", feature = "vfs"))]
    #[test]
    fn profile_activation_uses_the_existing_cas_store_and_rolls_back() {
        let now = 100;
        let baseline_inventory = inventory(vec![resource(
            "gpu/a",
            "cuda",
            Some(8 * 1024 * 1024 * 1024),
            now,
        )]);
        let plan = policy(&[("large", 7, Some(8 * 1024 * 1024 * 1024))])
            .plan(&baseline_inventory, now)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut store = crate::live_activation::ActivationStore::open(dir.path()).unwrap();
        let mut drain = FakeDrain {
            fail: false,
            calls: 0,
        };
        let view = plan
            .activate_after_drain(
                &baseline_inventory,
                now,
                &mut drain,
                &mut store,
                "umie.image",
                "base",
                "module",
                "owner",
            )
            .unwrap();
        assert_eq!(drain.calls, 1);
        assert_eq!(view.value, Some(7));
        assert_eq!(view.generation, 2);

        let mut refused = FakeDrain {
            fail: true,
            calls: 0,
        };
        assert!(
            plan.activate_after_drain(
                &baseline_inventory,
                now,
                &mut refused,
                &mut store,
                "umie.image",
                "base",
                "module",
                "owner"
            )
            .is_err()
        );
        let current = store
            .current("umie.image", "base", "module")
            .unwrap()
            .unwrap();
        assert_eq!(current.generation, 2);
        assert_eq!(current.value, Some(7));

        let rolled = plan
            .rollback(&mut store, "umie.image", "base", "module", "owner")
            .unwrap();
        assert_eq!(rolled.generation, 3);
        assert_eq!(rolled.value, None);
        assert!(
            plan.activate_after_drain(
                &baseline_inventory,
                now,
                &mut FakeDrain {
                    fail: false,
                    calls: 0
                },
                &mut store,
                "umie.image",
                "other-base",
                "module",
                "owner",
            )
            .is_err()
        );
    }
}

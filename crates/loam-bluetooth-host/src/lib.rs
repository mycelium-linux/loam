//! Host-side Bluetooth controller capability for `soil:bluetooth`.
//!
//! The transport, BlueZ policy, and platform addresses stay in this crate. A
//! Spore or a Canvas pairing panel sees only handles and the fields it needs to
//! show a human. The same service is used by the Loam plugin sidecar protocol
//! and by the local Unix-socket UI, so those two paths cannot drift.
//!
//! This is deliberately narrower than a general Bluetooth manager:
//! - discovery is bounded and stopped before returning;
//! - only controller-shaped devices are offered;
//! - pairing/connecting requires an explicit selected handle and an authorized
//!   Desktop from host policy;
//! - pairing never trusts or connects unrelated advertising devices;
//! - the adapter is never powered off/on or restarted by this crate.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod bluez;
pub use bluez::BluezBackend;

/// Longest discovery window. The WIT contract says 30 s, and the host enforces
/// it even when a caller asks for longer.
pub const MAX_SCAN_MS: u32 = 30_000;

/// Conservative controller ceiling. BlueZ does not report one; refusing before
/// a handshake starts is cheaper than discovering the limit by failure.
pub const DEFAULT_MAX_LINKS: u32 = 4;

/// Host policy. This is the Desktop ACL plus an optional MAC allowlist.
///
/// An empty allowlist means "any explicitly selected controller-shaped device
/// on an authorized Desktop", not "trust everything". A non-empty allowlist
/// narrows new pairings to those addresses; already-paired devices remain
/// manageable so an older bond does not become impossible to remove.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policy {
    /// Desktop ids allowed to read or mutate controller state.
    pub desktops: BTreeSet<String>,
    /// Optional uppercase/lowercase-insensitive controller MAC allowlist.
    #[serde(default)]
    pub allowed_device_ids: BTreeSet<String>,
    /// Permit a new controller that is not in `allowed_device_ids`.
    ///
    /// Defaults to true only when no allowlist is configured. A policy with an
    /// allowlist is strict unless it explicitly opts into unlisted devices.
    #[serde(default = "default_allow_unlisted")]
    pub allow_unlisted_controllers: bool,
    #[serde(default = "default_max_scan_ms")]
    pub max_scan_ms: u32,
    #[serde(default = "default_max_links")]
    pub max_links: u32,
}

fn default_allow_unlisted() -> bool {
    true
}
fn default_max_scan_ms() -> u32 {
    MAX_SCAN_MS
}
fn default_max_links() -> u32 {
    DEFAULT_MAX_LINKS
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            desktops: BTreeSet::new(),
            allowed_device_ids: BTreeSet::new(),
            allow_unlisted_controllers: true,
            max_scan_ms: MAX_SCAN_MS,
            max_links: DEFAULT_MAX_LINKS,
        }
    }
}

impl Policy {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let bytes = std::fs::read(path)
            .map_err(|e| Error::Io(format!("read Bluetooth policy {}: {e}", path.display())))?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Invalid(format!("parse Bluetooth policy: {e}")))?;
        let mut policy: Self = serde_json::from_value(value.clone())
            .map_err(|e| Error::Invalid(format!("parse Bluetooth policy: {e}")))?;
        // A configured allowlist is strict unless the file explicitly opts into
        // unlisted controllers. This keeps the "no blanket trust" default when
        // an operator adds MACs without learning the second flag.
        if value.get("allow_unlisted_controllers").is_none()
            && !policy.allowed_device_ids.is_empty()
        {
            policy.allow_unlisted_controllers = false;
        }
        policy.normalize();
        Ok(policy)
    }

    pub fn normalize(&mut self) {
        self.max_scan_ms = self.max_scan_ms.clamp(1, MAX_SCAN_MS);
        self.max_links = self.max_links.clamp(1, DEFAULT_MAX_LINKS);
        self.allowed_device_ids = self
            .allowed_device_ids
            .iter()
            .map(|id| id.to_ascii_uppercase())
            .collect();
    }

    #[must_use]
    pub fn authorizes_desktop(&self, desktop: &str) -> bool {
        self.desktops.contains(desktop)
    }

    #[must_use]
    pub fn allows_address(&self, address: &str) -> bool {
        self.allowed_device_ids
            .contains(&address.to_ascii_uppercase())
    }

    /// Refuse before any BlueZ mutation. An already-paired device can always be
    /// disconnected/forgotten by an authorized Desktop; a new one must be a
    /// controller and, when an allowlist is configured, be on it unless the
    /// policy explicitly permits unlisted controllers.
    pub fn authorize(&self, desktop: &str, device: &DeviceInfo) -> Result<(), Error> {
        if !self.authorizes_desktop(desktop) {
            return Err(Error::Denied(format!(
                "Desktop {desktop:?} is not authorized for Bluetooth controllers"
            )));
        }
        if !device.is_controller() {
            return Err(Error::Denied(format!(
                "{} is not a controller-shaped device",
                device.display_name()
            )));
        }
        if !device.paired
            && !self.allowed_device_ids.is_empty()
            && !self.allow_unlisted_controllers
            && !self.allows_address(&device.address)
        {
            return Err(Error::Denied(format!(
                "{} is not in the controller allowlist",
                device.display_name()
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ControllerKind {
    Dualsense,
    Xbox,
    Gamepad,
    Other,
}

impl ControllerKind {
    #[must_use]
    pub fn classify(name: &str, icon: Option<&str>, class: Option<u32>) -> Self {
        let text = name.to_ascii_lowercase();
        if text.contains("dualsense")
            || text.contains("dualshock")
            || text.contains("playstation")
            || text.contains("sony wireless controller")
        {
            return Self::Dualsense;
        }
        if text.contains("xbox") {
            return Self::Xbox;
        }
        if text.contains("gamepad")
            || text.contains("controller")
            || text.contains("joy-con")
            || text.contains("switch pro")
            || text.contains("8bitdo")
            || text.contains("stadia")
            || icon == Some("input-gaming")
            || class.is_some_and(is_gamepad_class)
        {
            return Self::Gamepad;
        }
        Self::Other
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Classic,
    Le,
    Dual,
    Unknown,
}

impl Transport {
    #[must_use]
    pub fn from_services(services: &[String], kind: ControllerKind) -> Self {
        const CLASSIC_HID: &str = "00001124-0000-1000-8000-00805f9b34fb";
        const BLE_HID: &str = "00001812-0000-1000-8000-00805f9b34fb";
        let classic = services
            .iter()
            .any(|uuid| uuid.eq_ignore_ascii_case(CLASSIC_HID));
        let le = services
            .iter()
            .any(|uuid| uuid.eq_ignore_ascii_case(BLE_HID));
        match (classic, le) {
            (true, true) => Self::Dual,
            (true, false) => Self::Classic,
            (false, true) => Self::Le,
            (false, false) => match kind {
                ControllerKind::Xbox => Self::Le,
                ControllerKind::Dualsense | ControllerKind::Gamepad => Self::Classic,
                ControllerKind::Other => Self::Unknown,
            },
        }
    }
}

fn is_gamepad_class(class: u32) -> bool {
    // Bluetooth Class of Device: major class bits 8..12, minor bits 2..7.
    let major = (class >> 8) & 0x1f;
    let minor = (class >> 2) & 0x3f;
    major == 0x05 && matches!(minor, 0x01 | 0x02)
}

/// One BlueZ device, kept host-side. `address` is never serialized to a Spore
/// or the Canvas panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub address: String,
    pub name: Option<String>,
    pub alias: Option<String>,
    pub rssi: Option<i16>,
    pub paired: bool,
    pub bonded: bool,
    pub trusted: bool,
    pub connected: bool,
    pub icon: Option<String>,
    pub class: Option<u32>,
    pub services: Vec<String>,
    pub battery_percent: Option<u8>,
}

impl DeviceInfo {
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.alias
            .as_deref()
            .or(self.name.as_deref())
            .unwrap_or("unnamed Bluetooth device")
    }

    #[must_use]
    pub fn kind(&self) -> ControllerKind {
        ControllerKind::classify(self.display_name(), self.icon.as_deref(), self.class)
    }

    #[must_use]
    pub fn transport(&self) -> Transport {
        Transport::from_services(&self.services, self.kind())
    }

    #[must_use]
    pub fn is_controller(&self) -> bool {
        self.kind() != ControllerKind::Other
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdapterInfo {
    pub id: String,
    pub name: String,
    pub alias: String,
    pub address: String,
    pub powered: bool,
    pub pairable: bool,
    pub discovering: bool,
}

impl AdapterInfo {
    #[must_use]
    pub fn ready(&self) -> bool {
        self.powered
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AdapterView {
    pub id: String,
    pub name: String,
    pub address: String,
    pub powered: bool,
    pub pairable: bool,
    pub discovering: bool,
    pub ready: bool,
}

impl From<AdapterInfo> for AdapterView {
    fn from(info: AdapterInfo) -> Self {
        Self {
            ready: info.ready(),
            id: info.id,
            name: info.alias,
            address: info.address,
            powered: info.powered,
            pairable: info.pairable,
            discovering: info.discovering,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceView {
    pub handle: u32,
    pub name: Option<String>,
    pub kind: ControllerKind,
    pub transport: Transport,
    pub state: &'static str,
    pub rssi: Option<i16>,
    pub battery_percent: Option<u8>,
    pub controller: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinkView {
    pub link: u32,
    pub device: u32,
    pub name: Option<String>,
    pub kind: ControllerKind,
    pub connected: bool,
    pub paired: bool,
    pub battery_percent: Option<u8>,
}

/// A transport the service can drive. The real implementation is BlueZ; tests
/// use a recording fake, so policy and protocol behavior are testable without a
/// radio.
pub trait Backend: Send {
    fn adapter(&mut self) -> Result<AdapterInfo, Error>;
    fn devices(&mut self) -> Result<Vec<DeviceInfo>, Error>;
    fn scan(&mut self, timeout_ms: u64) -> Result<Vec<DeviceInfo>, Error>;
    fn pair(&mut self, address: &str) -> Result<(), Error>;
    fn connect(&mut self, address: &str) -> Result<(), Error>;
    fn disconnect(&mut self, address: &str) -> Result<(), Error>;
    fn status(&mut self, address: &str) -> Result<DeviceInfo, Error>;
    fn battery(&mut self, address: &str) -> Result<Option<u8>, Error>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Denied(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    NotConnected(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    OverBudget(String),
    #[error("{0}")]
    NotReady(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Io(String),
}

impl Error {
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Denied(_) => "denied",
            Self::NotFound(_) => "not_found",
            Self::NotConnected(_) => "not_connected",
            Self::Timeout(_) => "timeout",
            Self::OverBudget(_) => "over_budget",
            Self::NotReady(_) => "not_ready",
            Self::Invalid(_) => "invalid",
            Self::Io(_) => "io",
        }
    }
}

struct LinkState {
    handle: u32,
    address: String,
}

/// The policy + handle mapping shared by the IPC and socket front doors.
pub struct ControllerService<B: Backend> {
    backend: B,
    policy: Policy,
    devices: BTreeMap<u32, DeviceInfo>,
    addresses: BTreeMap<String, u32>,
    links: BTreeMap<u32, LinkState>,
    next_handle: u32,
    next_link: u32,
}

impl<B: Backend> ControllerService<B> {
    pub fn new(backend: B, mut policy: Policy) -> Self {
        policy.normalize();
        Self {
            backend,
            policy,
            devices: BTreeMap::new(),
            addresses: BTreeMap::new(),
            links: BTreeMap::new(),
            next_handle: 1,
            next_link: 1,
        }
    }

    #[must_use]
    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn adapter(&mut self) -> Result<AdapterView, Error> {
        self.backend.adapter().map(AdapterView::from)
    }

    pub fn max_links(&self) -> u32 {
        self.policy.max_links
    }

    pub fn known(&mut self, desktop: &str) -> Result<Vec<DeviceView>, Error> {
        self.require_desktop(desktop)?;
        let devices = self.backend.devices()?;
        Ok(self.absorb(devices))
    }

    pub fn scan(&mut self, desktop: &str, timeout_ms: u32) -> Result<Vec<DeviceView>, Error> {
        self.require_desktop(desktop)?;
        let adapter = self.backend.adapter()?;
        if !adapter.ready() {
            return Err(Error::NotReady(
                "Bluetooth adapter is not powered; use the system Bluetooth UI or enable it outside this host"
                    .into(),
            ));
        }
        let timeout = timeout_ms.clamp(1, self.policy.max_scan_ms.min(MAX_SCAN_MS)) as u64;
        let devices = self.backend.scan(timeout)?;
        Ok(self.absorb(devices))
    }

    pub fn pair(&mut self, desktop: &str, handle: u32) -> Result<DeviceView, Error> {
        let device = self.selected(desktop, handle)?;
        self.policy.authorize(desktop, &device)?;
        self.backend.pair(&device.address)?;
        let fresh = self.backend.status(&device.address)?;
        let handle = self.absorb_one(fresh);
        self.view(handle)
            .ok_or_else(|| Error::NotFound(format!("device handle {handle}")))
    }

    pub fn connect(&mut self, desktop: &str, handle: u32) -> Result<LinkView, Error> {
        let device = self.selected(desktop, handle)?;
        self.policy.authorize(desktop, &device)?;
        if let Some((id, _)) = self
            .links
            .iter()
            .find(|(_, link)| link.address.eq_ignore_ascii_case(&device.address))
        {
            return self.link_view(*id);
        }
        if self.links.len() >= self.policy.max_links as usize {
            return Err(Error::OverBudget(format!(
                "{} of {} controller links are already open",
                self.links.len(),
                self.policy.max_links
            )));
        }
        // Pairing may already have brought the HID link up. Do not issue a
        // second Connect for a device BlueZ reports as connected; it can return
        // AlreadyConnected even though the requested end state is already true.
        if !device.connected {
            self.backend.connect(&device.address)?;
        }
        let fresh = self.backend.status(&device.address)?;
        self.absorb_one(fresh);
        let id = self.alloc_link();
        self.links.insert(
            id,
            LinkState {
                handle,
                address: device.address,
            },
        );
        self.link_view(id)
    }

    pub fn disconnect(&mut self, desktop: &str, link: u32) -> Result<(), Error> {
        self.require_desktop(desktop)?;
        let state = self
            .links
            .get(&link)
            .ok_or_else(|| Error::NotConnected(format!("link {link}")))?;
        let address = state.address.clone();
        self.backend.disconnect(&address)?;
        self.links.remove(&link);
        if let Ok(fresh) = self.backend.status(&address) {
            self.absorb_one(fresh);
        }
        Ok(())
    }

    pub fn status(&mut self, desktop: &str, link: u32) -> Result<LinkView, Error> {
        self.require_desktop(desktop)?;
        let state = self
            .links
            .get(&link)
            .ok_or_else(|| Error::NotConnected(format!("link {link}")))?;
        let fresh = self.backend.status(&state.address)?;
        self.absorb_one(fresh);
        self.link_view(link)
    }

    pub fn battery(&mut self, desktop: &str, link: u32) -> Result<Option<u8>, Error> {
        self.require_desktop(desktop)?;
        let state = self
            .links
            .get(&link)
            .ok_or_else(|| Error::NotConnected(format!("link {link}")))?;
        self.backend.battery(&state.address)
    }

    fn require_desktop(&self, desktop: &str) -> Result<(), Error> {
        if desktop.trim().is_empty() {
            return Err(Error::Invalid("desktop is required".into()));
        }
        if !self.policy.authorizes_desktop(desktop) {
            return Err(Error::Denied(format!(
                "Desktop {desktop:?} is not authorized for Bluetooth controllers"
            )));
        }
        Ok(())
    }

    fn selected(&mut self, desktop: &str, handle: u32) -> Result<DeviceInfo, Error> {
        self.require_desktop(desktop)?;
        self.devices
            .get(&handle)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("device handle {handle}")))
    }

    fn alloc_link(&mut self) -> u32 {
        let id = self.next_link;
        self.next_link = self.next_link.wrapping_add(1).max(1);
        id
    }

    fn absorb(&mut self, devices: Vec<DeviceInfo>) -> Vec<DeviceView> {
        let mut handles = Vec::with_capacity(devices.len());
        for device in devices {
            if !device.is_controller() && !self.policy.allows_address(&device.address) {
                continue;
            }
            handles.push(self.absorb_one(device));
        }
        handles
            .into_iter()
            .filter_map(|handle| self.view(handle))
            .collect()
    }

    fn absorb_one(&mut self, device: DeviceInfo) -> u32 {
        let key = device.address.to_ascii_uppercase();
        let handle = if let Some(existing) = self.addresses.get(&key) {
            *existing
        } else {
            let handle = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(1).max(1);
            self.addresses.insert(key, handle);
            handle
        };
        self.devices.insert(handle, device);
        handle
    }

    fn view(&self, handle: u32) -> Option<DeviceView> {
        let device = self.devices.get(&handle)?;
        Some(DeviceView {
            handle,
            name: Some(device.display_name().to_owned()),
            kind: device.kind(),
            transport: device.transport(),
            state: if device.connected {
                "connected"
            } else if device.paired {
                "paired"
            } else {
                "discovered"
            },
            rssi: device.rssi,
            battery_percent: device.battery_percent,
            controller: device.is_controller(),
        })
    }

    fn link_view(&self, link: u32) -> Result<LinkView, Error> {
        let state = self
            .links
            .get(&link)
            .ok_or_else(|| Error::NotConnected(format!("link {link}")))?;
        let device = self
            .devices
            .get(&state.handle)
            .ok_or_else(|| Error::NotFound(format!("device handle {}", state.handle)))?;
        Ok(LinkView {
            link,
            device: state.handle,
            name: Some(device.display_name().to_owned()),
            kind: device.kind(),
            connected: device.connected,
            paired: device.paired,
            battery_percent: device.battery_percent,
        })
    }
}

#[derive(Debug, Deserialize)]
struct WireRequest {
    method: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct WireResponse {
    ok: bool,
    payload: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DesktopRequest {
    desktop: String,
}

#[derive(Debug, Deserialize)]
struct ScanRequest {
    desktop: String,
    #[serde(default = "default_scan_ms")]
    timeout_ms: u32,
}

fn default_scan_ms() -> u32 {
    15_000
}

#[derive(Debug, Deserialize)]
struct DeviceRequest {
    desktop: String,
    #[serde(alias = "handle")]
    device: u32,
}

#[derive(Debug, Deserialize)]
struct LinkRequest {
    desktop: String,
    link: u32,
}

/// Handle one newline-delimited request object. This is the exact Loam plugin
/// IPC wire shape: `method` + `payload`, one JSON object per line.
pub fn wire_request<B: Backend>(service: &mut ControllerService<B>, line: &[u8]) -> Vec<u8> {
    let response = match serde_json::from_slice::<WireRequest>(line) {
        Ok(request) => {
            let payload = if request.payload.is_null() {
                request.params
            } else {
                request.payload
            };
            match dispatch(service, &request.method, payload) {
                Ok(payload) => WireResponse {
                    ok: true,
                    payload,
                    error: None,
                    message: None,
                },
                Err(error) => WireResponse {
                    ok: false,
                    payload: Value::Null,
                    error: Some(error.code()),
                    message: Some(error.to_string()),
                },
            }
        }
        Err(error) => WireResponse {
            ok: false,
            payload: Value::Null,
            error: Some("invalid"),
            message: Some(format!("malformed request: {error}")),
        },
    };
    serde_json::to_vec(&response).unwrap_or_else(|_| {
        br#"{"ok":false,"payload":null,"error":"io","message":"serialize response"}"#.to_vec()
    })
}

fn dispatch<B: Backend>(
    service: &mut ControllerService<B>,
    method: &str,
    payload: Value,
) -> Result<Value, Error> {
    match method {
        "adapter.status" | "adapter" => {
            Ok(serde_json::to_value(service.adapter()?).map_err(|e| Error::Io(e.to_string()))?)
        }
        "max_links" | "max-links" => Ok(json!(service.max_links())),
        "devices.known" | "known" => {
            let request: DesktopRequest = parse(payload)?;
            Ok(serde_json::to_value(service.known(&request.desktop)?)
                .map_err(|e| Error::Io(e.to_string()))?)
        }
        "devices.scan" | "scan" => {
            let request: ScanRequest = parse(payload)?;
            Ok(
                serde_json::to_value(service.scan(&request.desktop, request.timeout_ms)?)
                    .map_err(|e| Error::Io(e.to_string()))?,
            )
        }
        "devices.pair" | "pair" => {
            let request: DeviceRequest = parse(payload)?;
            Ok(
                serde_json::to_value(service.pair(&request.desktop, request.device)?)
                    .map_err(|e| Error::Io(e.to_string()))?,
            )
        }
        "devices.connect" | "connect" => {
            let request: DeviceRequest = parse(payload)?;
            Ok(
                serde_json::to_value(service.connect(&request.desktop, request.device)?)
                    .map_err(|e| Error::Io(e.to_string()))?,
            )
        }
        "links.disconnect" | "disconnect" => {
            let request: LinkRequest = parse(payload)?;
            service.disconnect(&request.desktop, request.link)?;
            Ok(Value::Null)
        }
        "links.status" | "status" => {
            let request: LinkRequest = parse(payload)?;
            Ok(
                serde_json::to_value(service.status(&request.desktop, request.link)?)
                    .map_err(|e| Error::Io(e.to_string()))?,
            )
        }
        "links.battery" | "battery" => {
            let request: LinkRequest = parse(payload)?;
            Ok(json!(service.battery(&request.desktop, request.link)?))
        }
        other => Err(Error::Invalid(format!("unknown method {other:?}"))),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(payload: Value) -> Result<T, Error> {
    serde_json::from_value(payload).map_err(|e| Error::Invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_covers_dualsense_xbox_and_non_controllers() {
        assert_eq!(
            ControllerKind::classify("Sony Wireless Controller", Some("input-gaming"), None),
            ControllerKind::Dualsense
        );
        assert_eq!(
            ControllerKind::classify("DualSense Wireless Controller", None, None),
            ControllerKind::Dualsense
        );
        assert_eq!(
            ControllerKind::classify("Xbox Wireless Controller", None, None),
            ControllerKind::Xbox
        );
        assert_eq!(
            ControllerKind::classify("8BitDo Pro 2", None, Some(0x0005_0804)),
            ControllerKind::Gamepad
        );
        assert_eq!(
            ControllerKind::classify("AirPods Pro", None, None),
            ControllerKind::Other
        );
    }

    #[test]
    fn transport_uses_hid_uuids() {
        let classic = vec!["00001124-0000-1000-8000-00805f9b34fb".to_string()];
        let le = vec!["00001812-0000-1000-8000-00805f9b34fb".to_string()];
        assert_eq!(
            Transport::from_services(&classic, ControllerKind::Dualsense),
            Transport::Classic
        );
        assert_eq!(
            Transport::from_services(&le, ControllerKind::Xbox),
            Transport::Le
        );
    }

    #[test]
    fn policy_refuses_unauthorized_desktop_before_backend() {
        let mut policy = Policy::default();
        policy.desktops.insert("founder".into());
        let device = controller("AA:BB:CC:DD:EE:01", "DualSense Wireless Controller");
        assert!(policy.authorize("founder", &device).is_ok());
        assert!(matches!(
            policy.authorize("arcade", &device),
            Err(Error::Denied(_))
        ));
    }

    #[test]
    fn allowlist_narrows_unpaired_controllers() {
        let mut policy = Policy::default();
        policy.desktops.insert("founder".into());
        policy.allowed_device_ids.insert("AA:BB:CC:DD:EE:02".into());
        policy.allow_unlisted_controllers = false;
        let listed = controller("AA:BB:CC:DD:EE:02", "Xbox Wireless Controller");
        let unlisted = controller("AA:BB:CC:DD:EE:03", "DualSense Wireless Controller");
        assert!(policy.authorize("founder", &listed).is_ok());
        assert!(matches!(
            policy.authorize("founder", &unlisted),
            Err(Error::Denied(_))
        ));
    }

    #[test]
    fn non_controller_is_never_paired() {
        let mut policy = Policy::default();
        policy.desktops.insert("founder".into());
        let headphones = DeviceInfo {
            address: "AA:BB:CC:DD:EE:99".into(),
            name: Some("AirPods Pro".into()),
            alias: None,
            rssi: None,
            paired: false,
            bonded: false,
            trusted: false,
            connected: false,
            icon: Some("audio-headphones".into()),
            class: None,
            services: vec![],
            battery_percent: None,
        };
        assert!(matches!(
            policy.authorize("founder", &headphones),
            Err(Error::Denied(_))
        ));
    }

    pub(crate) fn controller(address: &str, name: &str) -> DeviceInfo {
        DeviceInfo {
            address: address.into(),
            name: Some(name.into()),
            alias: None,
            rssi: Some(-55),
            paired: false,
            bonded: false,
            trusted: false,
            connected: false,
            icon: Some("input-gaming".into()),
            class: None,
            services: vec!["00001124-0000-1000-8000-00805f9b34fb".into()],
            battery_percent: None,
        }
    }
}

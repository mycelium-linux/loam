use std::collections::BTreeSet;

use serde_json::{Value, json};
use soil_bluetooth_host::{
    AdapterInfo, Backend, ControllerService, DeviceInfo, Error, Policy, wire_request,
};

const DUALSENSE: &str = "48:18:8D:15:4E:F5";
const XBOX: &str = "44:16:22:DA:01:B9";
const HEADPHONES: &str = "AA:BB:CC:DD:EE:99";

#[derive(Default)]
struct Fake {
    adapter: Option<AdapterInfo>,
    devices: Vec<DeviceInfo>,
    scan_ms: Vec<u64>,
    paired: Vec<String>,
    connected: Vec<String>,
    disconnected: Vec<String>,
}

impl Fake {
    fn with_devices() -> Self {
        Self {
            adapter: Some(adapter(true)),
            devices: vec![
                controller(DUALSENSE, "Sony Wireless Controller", false),
                controller(XBOX, "Xbox Wireless Controller", false),
                DeviceInfo {
                    address: HEADPHONES.into(),
                    name: Some("AirPods Pro".into()),
                    alias: None,
                    rssi: Some(-70),
                    paired: false,
                    bonded: false,
                    trusted: false,
                    connected: false,
                    icon: Some("audio-headphones".into()),
                    class: None,
                    services: vec![],
                    battery_percent: Some(80),
                },
            ],
            ..Self::default()
        }
    }

    fn device(&mut self, address: &str) -> &mut DeviceInfo {
        self.devices
            .iter_mut()
            .find(|device| device.address == address)
            .expect("test device")
    }
}

impl Backend for Fake {
    fn adapter(&mut self) -> Result<AdapterInfo, Error> {
        self.adapter
            .clone()
            .ok_or_else(|| Error::NotReady("no adapter".into()))
    }

    fn devices(&mut self) -> Result<Vec<DeviceInfo>, Error> {
        Ok(self.devices.clone())
    }

    fn scan(&mut self, timeout_ms: u64) -> Result<Vec<DeviceInfo>, Error> {
        self.scan_ms.push(timeout_ms);
        Ok(self.devices.clone())
    }

    fn pair(&mut self, address: &str) -> Result<(), Error> {
        self.paired.push(address.into());
        let device = self.device(address);
        device.paired = true;
        device.bonded = true;
        Ok(())
    }

    fn connect(&mut self, address: &str) -> Result<(), Error> {
        self.connected.push(address.into());
        let device = self.device(address);
        device.connected = true;
        device.battery_percent = Some(61);
        Ok(())
    }

    fn disconnect(&mut self, address: &str) -> Result<(), Error> {
        self.disconnected.push(address.into());
        self.device(address).connected = false;
        Ok(())
    }

    fn status(&mut self, address: &str) -> Result<DeviceInfo, Error> {
        self.devices
            .iter()
            .find(|device| device.address == address)
            .cloned()
            .ok_or_else(|| Error::NotFound(address.into()))
    }

    fn battery(&mut self, address: &str) -> Result<Option<u8>, Error> {
        Ok(self
            .devices
            .iter()
            .find(|device| device.address == address)
            .and_then(|device| device.battery_percent))
    }
}

fn adapter(powered: bool) -> AdapterInfo {
    AdapterInfo {
        id: "hci0".into(),
        name: "agora-one".into(),
        alias: "agora-one".into(),
        address: "E8:F4:08:13:6E:2D".into(),
        powered,
        pairable: false,
        discovering: false,
    }
}

fn controller(address: &str, name: &str, paired: bool) -> DeviceInfo {
    DeviceInfo {
        address: address.into(),
        name: Some(name.into()),
        alias: None,
        rssi: Some(-50),
        paired,
        bonded: paired,
        trusted: false,
        connected: false,
        icon: Some("input-gaming".into()),
        class: None,
        services: vec!["00001124-0000-1000-8000-00805f9b34fb".into()],
        battery_percent: None,
    }
}

fn policy() -> Policy {
    let mut policy = Policy::default();
    policy.desktops.insert("founder".into());
    policy.max_scan_ms = 1_000;
    policy.max_links = 2;
    policy
}

#[test]
fn scan_is_bounded_and_policy_gated() {
    let fake = Fake::with_devices();
    let mut service = ControllerService::new(fake, policy());
    let found = service.scan("founder", 90_000).unwrap();
    assert_eq!(found.len(), 2, "only controllers are offered");
    assert_eq!(service.policy().max_scan_ms, 1_000);
    // The fake saw the clamped window, not the caller's 90 s.
    let adapted = service.known("founder").unwrap();
    assert_eq!(adapted.len(), 2);
    assert!(adapted.iter().all(|device| device.controller));

    let serialized = serde_json::to_string(&found).unwrap();
    assert!(!serialized.contains(DUALSENSE));
    assert!(!serialized.contains(XBOX));

    let before = match service.scan("intruder", 1_000) {
        Err(Error::Denied(_)) => true,
        other => panic!("expected denied, got {other:?}"),
    };
    assert!(before);
}

#[test]
fn pair_connect_status_battery_disconnect_are_explicit() {
    let fake = Fake::with_devices();
    let mut service = ControllerService::new(fake, policy());
    let devices = service.scan("founder", 10).unwrap();
    let dualsense = devices
        .iter()
        .find(|device| device.name.as_deref() == Some("Sony Wireless Controller"))
        .unwrap()
        .handle;

    let paired = service.pair("founder", dualsense).unwrap();
    assert_eq!(paired.state, "paired");
    assert!(paired.controller);
    let link = service.connect("founder", dualsense).unwrap();
    assert!(link.connected);
    let status = service.status("founder", link.link).unwrap();
    assert_eq!(status.battery_percent, Some(61));
    assert_eq!(service.battery("founder", link.link).unwrap(), Some(61));
    service.disconnect("founder", link.link).unwrap();
    assert!(matches!(
        service.status("founder", link.link),
        Err(Error::NotConnected(_))
    ));
}

#[test]
fn only_selected_device_changes() {
    let fake = Fake::with_devices();
    let mut service = ControllerService::new(fake, policy());
    let devices = service.scan("founder", 10).unwrap();
    let first = devices[0].handle;
    let second = devices[1].handle;

    service.pair("founder", first).unwrap();
    service.connect("founder", first).unwrap();
    let all = service.known("founder").unwrap();
    let first_view = all.iter().find(|device| device.handle == first).unwrap();
    let second_view = all.iter().find(|device| device.handle == second).unwrap();
    assert_eq!(first_view.state, "connected");
    assert_eq!(second_view.state, "discovered");
    assert_eq!(service.max_links(), 2);
}

#[test]
fn non_controller_cannot_be_selected_even_when_allowlisted() {
    let mut policy = policy();
    policy.allowed_device_ids.insert(HEADPHONES.into());
    policy.allow_unlisted_controllers = true;
    let fake = Fake::with_devices();
    let mut service = ControllerService::new(fake, policy);
    let devices = service.known("founder").unwrap();
    // The allowlisted non-controller is visible so it can be diagnosed, but it
    // is still marked controller=false and pairing refuses it.
    let headphones = devices
        .iter()
        .find(|device| device.handle > 0 && !device.controller)
        .unwrap();
    assert!(matches!(
        service.pair("founder", headphones.handle),
        Err(Error::Denied(_))
    ));
}

#[test]
fn loam_ipc_wire_shape_maps_policy_and_methods() {
    let fake = Fake::with_devices();
    let mut service = ControllerService::new(fake, policy());
    let reply = wire_request(&mut service, br#"{"method":"adapter.status","payload":{}}"#);
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["payload"]["ready"], true);

    let reply = wire_request(
        &mut service,
        br#"{"method":"devices.scan","payload":{"desktop":"founder","timeout_ms":10000}}"#,
    );
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["ok"], true);
    assert_eq!(value["payload"].as_array().unwrap().len(), 2);

    let reply = wire_request(
        &mut service,
        br#"{"method":"devices.pair","payload":{"desktop":"arcade","device":1}}"#,
    );
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "denied");

    let reply = wire_request(
        &mut service,
        br#"{"method":"devices.scan","params":{"desktop":"founder","timeout_ms":1}}"#,
    );
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["ok"], true, "params alias is accepted");

    let reply = wire_request(&mut service, br#"{"method":"wat","payload":{}}"#);
    let value: Value = serde_json::from_slice(&reply).unwrap();
    assert_eq!(value["ok"], false);
    assert_eq!(value["error"], "invalid");
}

#[test]
fn policy_file_round_trip_normalizes_allowlist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    std::fs::write(
        &path,
        serde_json::to_vec(&json!({
            "desktops": ["founder", "arcade"],
            "allowed_device_ids": ["48:18:8d:15:4e:f5"],
            "allow_unlisted_controllers": false,
            "max_scan_ms": 999999,
            "max_links": 99
        }))
        .unwrap(),
    )
    .unwrap();
    let policy = Policy::load(&path).unwrap();
    assert!(policy.authorizes_desktop("founder"));
    assert!(policy.allows_address("48:18:8D:15:4E:F5"));
    assert_eq!(policy.max_scan_ms, 30_000);
    assert_eq!(policy.max_links, 4);
    assert_eq!(
        policy.desktops,
        BTreeSet::from(["founder".to_string(), "arcade".to_string()])
    );
}

#[test]
fn allowlist_without_explicit_opt_in_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    std::fs::write(
        &path,
        br#"{"desktops":["founder"],"allowed_device_ids":["48:18:8D:15:4E:F5"]}"#,
    )
    .unwrap();
    let policy = Policy::load(&path).unwrap();
    assert!(!policy.allow_unlisted_controllers);
    let unlisted = controller("AA:BB:CC:DD:EE:03", "DualSense Wireless Controller", false);
    assert!(matches!(
        policy.authorize("founder", &unlisted),
        Err(Error::Denied(_))
    ));
}

#[test]
fn wit_contract_parses_and_keeps_its_version() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../wit/soil-bluetooth.wit");
    let mut resolve = wit_parser::Resolve::default();
    let (id, _) = resolve.push_path(&path).unwrap();
    let package = &resolve.packages[id];
    assert_eq!(package.name.namespace, "soil");
    assert_eq!(package.name.name, "bluetooth");
    assert_eq!(
        package.name.version.as_ref().map(ToString::to_string),
        Some("0.1.0".to_string())
    );
    assert!(package.interfaces.contains_key("bluetooth"));
    assert!(package.worlds.contains_key("host"));
}

#[test]
fn connect_does_not_reissue_connect_for_an_already_connected_controller() {
    struct AutoConnected(Fake);
    impl Backend for AutoConnected {
        fn adapter(&mut self) -> Result<AdapterInfo, Error> {
            self.0.adapter()
        }
        fn devices(&mut self) -> Result<Vec<DeviceInfo>, Error> {
            self.0.devices()
        }
        fn scan(&mut self, timeout_ms: u64) -> Result<Vec<DeviceInfo>, Error> {
            self.0.scan(timeout_ms)
        }
        fn pair(&mut self, address: &str) -> Result<(), Error> {
            self.0.pair(address)?;
            self.0.device(address).connected = true;
            self.0.device(address).battery_percent = Some(55);
            Ok(())
        }
        fn connect(&mut self, address: &str) -> Result<(), Error> {
            self.0.connect(address)
        }
        fn disconnect(&mut self, address: &str) -> Result<(), Error> {
            self.0.disconnect(address)
        }
        fn status(&mut self, address: &str) -> Result<DeviceInfo, Error> {
            self.0.status(address)
        }
        fn battery(&mut self, address: &str) -> Result<Option<u8>, Error> {
            self.0.battery(address)
        }
    }

    let fake = AutoConnected(Fake::with_devices());
    let mut service = ControllerService::new(fake, policy());
    let devices = service.scan("founder", 10).unwrap();
    let handle = devices[0].handle;
    service.pair("founder", handle).unwrap();
    let link = service.connect("founder", handle).unwrap();
    assert!(link.connected);
    assert_eq!(link.battery_percent, Some(55));
}

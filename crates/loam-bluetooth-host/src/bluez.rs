//! BlueZ backend for `soil:bluetooth`.
//!
//! Everything here is read/pair/connect/disconnect through the system bus. The
//! backend never powers the adapter on/off, never restarts `bluetoothd`, and
//! never changes `Trusted` on a device. A pairing call temporarily enables
//! adapter `Pairable` and restores the previous value before returning.

use std::{collections::HashMap, future::Future, time::Duration};

use zbus::proxy::Proxy;
use zbus::{Connection, fdo::ObjectManagerProxy, zvariant::OwnedObjectPath};

use crate::{AdapterInfo, Backend, DeviceInfo, Error};

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const BATTERY: &str = "org.bluez.Battery1";

type Objects = HashMap<
    OwnedObjectPath,
    HashMap<zbus::names::OwnedInterfaceName, HashMap<String, zbus::zvariant::OwnedValue>>,
>;

pub struct BluezBackend {
    runtime: tokio::runtime::Runtime,
    connection: Connection,
}

impl BluezBackend {
    pub fn new() -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| Error::Io(format!("build BlueZ runtime: {e}")))?;
        let connection = runtime
            .block_on(Connection::system())
            .map_err(|e| Error::NotReady(format!("system D-Bus / BlueZ unavailable: {e}")))?;
        let backend = Self {
            runtime,
            connection,
        };
        // Fail early with a typed readiness error rather than discovering it in
        // the first scan.
        let _ = backend.block_on(adapter_path(&backend.connection))?;
        Ok(backend)
    }

    fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime.block_on(future)
    }
}

impl Backend for BluezBackend {
    fn adapter(&mut self) -> Result<AdapterInfo, Error> {
        self.block_on(async {
            let path = adapter_path(&self.connection).await?;
            adapter_info(&self.connection, &path).await
        })
    }

    fn devices(&mut self) -> Result<Vec<DeviceInfo>, Error> {
        self.block_on(discover_devices(&self.connection))
    }

    fn scan(&mut self, timeout_ms: u64) -> Result<Vec<DeviceInfo>, Error> {
        self.block_on(async {
            let adapter = adapter_path(&self.connection).await?;
            let proxy = adapter_proxy(&self.connection, &adapter).await?;
            let was_discovering = proxy
                .get_property::<bool>("Discovering")
                .await
                .unwrap_or(false);
            if !proxy.get_property::<bool>("Powered").await.unwrap_or(false) {
                return Err(Error::NotReady("Bluetooth adapter is not powered".into()));
            }
            if !was_discovering {
                proxy
                    .call::<_, _, ()>("StartDiscovery", &())
                    .await
                    .map_err(|e| Error::Io(format!("StartDiscovery: {e}")))?;
            }
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            let result = discover_devices(&self.connection).await;
            if !was_discovering {
                let _ = proxy.call::<_, _, ()>("StopDiscovery", &()).await;
            }
            result
        })
    }

    fn pair(&mut self, address: &str) -> Result<(), Error> {
        self.block_on(async {
            let adapter_path = adapter_path(&self.connection).await?;
            let device_path = device_path_for_address(&self.connection, address).await?;
            let adapter = adapter_proxy(&self.connection, &adapter_path).await?;
            let device = device_proxy(&self.connection, &device_path).await?;
            let pairable_before = adapter
                .get_property::<bool>("Pairable")
                .await
                .unwrap_or(false);
            if !pairable_before {
                adapter
                    .set_property("Pairable", true)
                    .await
                    .map_err(|e| Error::Io(format!("set Pairable=true: {e}")))?;
            }
            let paired = tokio::time::timeout(
                Duration::from_secs(45),
                device.call::<_, _, ()>("Pair", &()),
            )
            .await;
            if !pairable_before {
                let _ = adapter.set_property("Pairable", false).await;
            }
            match paired {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Error::Io(format!("Pair {address}: {e}"))),
                Err(_) => Err(Error::Timeout(format!("Pair {address} exceeded 45 s"))),
            }
        })
    }

    fn connect(&mut self, address: &str) -> Result<(), Error> {
        self.block_on(async {
            let device_path = device_path_for_address(&self.connection, address).await?;
            let device = device_proxy(&self.connection, &device_path).await?;
            match tokio::time::timeout(
                Duration::from_secs(20),
                device.call::<_, _, ()>("Connect", &()),
            )
            .await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(Error::Io(format!("Connect {address}: {e}"))),
                Err(_) => Err(Error::Timeout(format!("Connect {address} exceeded 20 s"))),
            }
        })
    }

    fn disconnect(&mut self, address: &str) -> Result<(), Error> {
        self.block_on(async {
            let device_path = device_path_for_address(&self.connection, address).await?;
            let device = device_proxy(&self.connection, &device_path).await?;
            device
                .call::<_, _, ()>("Disconnect", &())
                .await
                .map_err(|e| Error::Io(format!("Disconnect {address}: {e}")))
        })
    }

    fn status(&mut self, address: &str) -> Result<DeviceInfo, Error> {
        self.block_on(async {
            let objects = managed_objects(&self.connection).await?;
            let path = path_for_address(&objects, address)
                .ok_or_else(|| Error::NotFound(address.to_string()))?;
            let interfaces = objects
                .get(&path)
                .ok_or_else(|| Error::NotFound(address.to_string()))?;
            device_info(&self.connection, &path, interfaces).await
        })
    }

    fn battery(&mut self, address: &str) -> Result<Option<u8>, Error> {
        self.block_on(async {
            let objects = managed_objects(&self.connection).await?;
            let path = path_for_address(&objects, address)
                .ok_or_else(|| Error::NotFound(address.to_string()))?;
            let interfaces = objects
                .get(&path)
                .ok_or_else(|| Error::NotFound(address.to_string()))?;
            battery_info(&self.connection, &path, interfaces).await
        })
    }
}

async fn managed_objects(connection: &Connection) -> Result<Objects, Error> {
    let manager = ObjectManagerProxy::builder(connection)
        .destination(BLUEZ)
        .map_err(|e| Error::Io(e.to_string()))?
        .path("/")
        .map_err(|e| Error::Io(e.to_string()))?
        .build()
        .await
        .map_err(|e| Error::Io(format!("BlueZ ObjectManager: {e}")))?;
    manager
        .get_managed_objects()
        .await
        .map_err(|e| Error::Io(format!("GetManagedObjects: {e}")))
}

async fn adapter_path(connection: &Connection) -> Result<OwnedObjectPath, Error> {
    let objects = managed_objects(connection).await?;
    objects
        .iter()
        .find(|(_, interfaces)| has_interface(interfaces, ADAPTER))
        .map(|(path, _)| path.clone())
        .ok_or_else(|| Error::NotReady("no BlueZ Bluetooth adapter".into()))
}

async fn adapter_proxy<'a>(
    connection: &'a Connection,
    path: &'a OwnedObjectPath,
) -> Result<Proxy<'a>, Error> {
    Proxy::new(connection, BLUEZ, path.as_str(), ADAPTER)
        .await
        .map_err(|e| Error::Io(format!("adapter proxy: {e}")))
}

async fn device_proxy<'a>(
    connection: &'a Connection,
    path: &'a OwnedObjectPath,
) -> Result<Proxy<'a>, Error> {
    Proxy::new(connection, BLUEZ, path.as_str(), DEVICE)
        .await
        .map_err(|e| Error::Io(format!("device proxy: {e}")))
}

fn has_interface(
    interfaces: &HashMap<
        zbus::names::OwnedInterfaceName,
        HashMap<String, zbus::zvariant::OwnedValue>,
    >,
    name: &str,
) -> bool {
    interfaces
        .keys()
        .any(|interface| interface.as_str() == name)
}

async fn adapter_info(
    connection: &Connection,
    path: &OwnedObjectPath,
) -> Result<AdapterInfo, Error> {
    let proxy = adapter_proxy(connection, path).await?;
    Ok(AdapterInfo {
        id: path
            .as_str()
            .strip_prefix("/org/bluez/")
            .unwrap_or(path.as_str())
            .to_string(),
        name: proxy
            .get_property::<String>("Name")
            .await
            .unwrap_or_default(),
        alias: proxy
            .get_property::<String>("Alias")
            .await
            .unwrap_or_else(|_| path.to_string()),
        address: proxy
            .get_property::<String>("Address")
            .await
            .unwrap_or_default(),
        powered: proxy.get_property::<bool>("Powered").await.unwrap_or(false),
        pairable: proxy
            .get_property::<bool>("Pairable")
            .await
            .unwrap_or(false),
        discovering: proxy
            .get_property::<bool>("Discovering")
            .await
            .unwrap_or(false),
    })
}

async fn discover_devices(connection: &Connection) -> Result<Vec<DeviceInfo>, Error> {
    let objects = managed_objects(connection).await?;
    let mut devices = Vec::new();
    for (path, interfaces) in &objects {
        if !has_interface(interfaces, DEVICE) {
            continue;
        }
        match device_info(connection, path, interfaces).await {
            Ok(device) => devices.push(device),
            Err(error) => eprintln!("bluetooth: skip {}: {error}", path.as_str()),
        }
    }
    devices.sort_by(|a, b| a.address.cmp(&b.address));
    Ok(devices)
}

async fn device_info(
    connection: &Connection,
    path: &OwnedObjectPath,
    interfaces: &HashMap<
        zbus::names::OwnedInterfaceName,
        HashMap<String, zbus::zvariant::OwnedValue>,
    >,
) -> Result<DeviceInfo, Error> {
    let proxy = device_proxy(connection, path).await?;
    let address = proxy
        .get_property::<String>("Address")
        .await
        .unwrap_or_default();
    if address.is_empty() {
        return Err(Error::NotFound(format!("device at {}", path.as_str())));
    }
    Ok(DeviceInfo {
        address,
        name: proxy.get_property::<String>("Name").await.ok(),
        alias: proxy.get_property::<String>("Alias").await.ok(),
        rssi: proxy.get_property::<i16>("RSSI").await.ok(),
        paired: proxy.get_property::<bool>("Paired").await.unwrap_or(false),
        bonded: proxy.get_property::<bool>("Bonded").await.unwrap_or(false),
        trusted: proxy.get_property::<bool>("Trusted").await.unwrap_or(false),
        connected: proxy
            .get_property::<bool>("Connected")
            .await
            .unwrap_or(false),
        icon: proxy.get_property::<String>("Icon").await.ok(),
        class: proxy.get_property::<u32>("Class").await.ok(),
        services: proxy
            .get_property::<Vec<String>>("UUIDs")
            .await
            .unwrap_or_default(),
        battery_percent: battery_info(connection, path, interfaces).await?,
    })
}

async fn battery_info(
    connection: &Connection,
    path: &OwnedObjectPath,
    interfaces: &HashMap<
        zbus::names::OwnedInterfaceName,
        HashMap<String, zbus::zvariant::OwnedValue>,
    >,
) -> Result<Option<u8>, Error> {
    if !has_interface(interfaces, BATTERY) {
        return Ok(None);
    }
    let proxy = Proxy::new(connection, BLUEZ, path.as_str(), BATTERY)
        .await
        .map_err(|e| Error::Io(format!("battery proxy: {e}")))?;
    Ok(proxy.get_property::<u8>("Percentage").await.ok())
}

async fn device_path_for_address(
    connection: &Connection,
    address: &str,
) -> Result<OwnedObjectPath, Error> {
    let objects = managed_objects(connection).await?;
    path_for_address(&objects, address).ok_or_else(|| Error::NotFound(address.to_string()))
}

fn path_for_address(objects: &Objects, address: &str) -> Option<OwnedObjectPath> {
    objects.iter().find_map(|(path, interfaces)| {
        if !has_interface(interfaces, DEVICE) {
            return None;
        }
        // The object path contains the address as dev_XX_XX_..., but reading
        // the property is authoritative. Use the path suffix as a cheap filter
        // and let callers rely on `status`/`device_info` for the final answer.
        let quoted = address.to_ascii_uppercase().replace(':', "_");
        let suffix = format!("DEV_{quoted}");
        path.as_str()
            .to_ascii_uppercase()
            .contains(&suffix)
            .then(|| path.clone())
    })
}

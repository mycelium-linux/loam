//! Egress profiles. A direct profile uses the host route. A protected profile
//! verifies the named tunnel interface still owns the configured local address
//! and binds every peer socket to that address. There is deliberately no
//! fallback: if the tunnel is absent or the address moved, the connection is
//! refused before a socket is opened.

use std::{
    fmt, io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};

use crate::Error;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedTransport {
    /// Linux interface name, e.g. `wg0` or `tun0`.
    pub interface: String,
    /// Address assigned to that interface. Peer sockets bind to it.
    pub bind_address: IpAddr,
    /// Human label for records and diagnostics; never a credential.
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransportProfile {
    Direct,
    Protected(ProtectedTransport),
}

impl TransportProfile {
    pub fn direct() -> Self {
        Self::Direct
    }

    pub fn protected(
        interface: impl Into<String>,
        bind_address: IpAddr,
        label: impl Into<String>,
    ) -> Self {
        Self::Protected(ProtectedTransport {
            interface: interface.into(),
            bind_address,
            label: label.into(),
        })
    }

    pub fn is_protected(&self) -> bool {
        matches!(self, Self::Protected(_))
    }
}

/// A host fact: does this tunnel still exist, is it up, and does it still own
/// the configured address? The production probe reads `getifaddrs`; tests
/// substitute a fixture that can drop the tunnel without touching host routes
/// or firewalls.
pub trait TunnelProbe: Send + Sync {
    fn verify(&self, transport: &ProtectedTransport) -> Result<(), Error>;
}

/// Production tunnel check. Unix only; a protected profile on another platform
/// fails closed because this adapter cannot prove the tunnel.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemTunnelProbe;

impl TunnelProbe for SystemTunnelProbe {
    #[cfg(unix)]
    fn verify(&self, transport: &ProtectedTransport) -> Result<(), Error> {
        use nix::ifaddrs::getifaddrs;
        use nix::net::if_::InterfaceFlags;

        let addresses = getifaddrs().map_err(|error| {
            Error::Transport(format!(
                "cannot inspect interfaces for protected profile {}: {error}",
                transport.label
            ))
        })?;
        let mut seen_interface = false;
        for ifaddr in addresses {
            if ifaddr.interface_name != transport.interface {
                continue;
            }
            seen_interface = true;
            if !ifaddr.flags.contains(InterfaceFlags::IFF_UP) {
                continue;
            }
            let Some(address) = ifaddr.address else {
                continue;
            };
            if let Some(ipv4) = address.as_sockaddr_in()
                && IpAddr::V4(ipv4.ip()) == transport.bind_address
            {
                return Ok(());
            }
            if let Some(ipv6) = address.as_sockaddr_in6()
                && IpAddr::V6(ipv6.ip()) == transport.bind_address
            {
                return Ok(());
            }
        }
        if seen_interface {
            Err(Error::Transport(format!(
                "protected transport {} is down or no longer owns {}",
                transport.label, transport.bind_address
            )))
        } else {
            Err(Error::Transport(format!(
                "protected transport {} (interface {}) is absent",
                transport.label, transport.interface
            )))
        }
    }

    #[cfg(not(unix))]
    fn verify(&self, transport: &ProtectedTransport) -> Result<(), Error> {
        Err(Error::Transport(format!(
            "protected transport {} cannot be verified on this platform",
            transport.label
        )))
    }
}

/// Connect one peer through the configured profile.
pub(crate) fn connect(
    profile: &TransportProfile,
    probe: &dyn TunnelProbe,
    peer: SocketAddr,
    timeout: Duration,
) -> Result<std::net::TcpStream, Error> {
    let bind_address = match profile {
        TransportProfile::Direct => None,
        TransportProfile::Protected(protected) => {
            probe.verify(protected)?;
            Some(protected.bind_address)
        }
    };
    if let Some(bind_address) = bind_address
        && bind_address.is_ipv4() != peer.is_ipv4()
    {
        return Err(Error::Transport(format!(
            "cannot bind {bind_address} to {peer}; address families differ"
        )));
    }
    let domain = if peer.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
        .map_err(io_error("create peer socket"))?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(io_error("set peer read timeout"))?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(io_error("set peer write timeout"))?;
    if let Some(bind_address) = bind_address {
        socket
            .bind(&SocketAddr::new(bind_address, 0).into())
            .map_err(io_error("bind protected peer socket"))?;
    }
    socket
        .connect_timeout(&peer.into(), timeout)
        .map_err(|error| {
            Error::Transport(format!(
                "{} peer connect to {peer} failed: {error}",
                profile_name(profile)
            ))
        })?;
    Ok(socket.into())
}

/// Bind and connect a UDP socket through the configured profile. Protected
/// transport is verified before the socket is created and the socket is bound
/// to the tunnel address, so discovery packets cannot leak direct.
pub(crate) fn connect_udp(
    profile: &TransportProfile,
    probe: &dyn TunnelProbe,
    peer: SocketAddr,
    timeout: Duration,
) -> Result<std::net::UdpSocket, Error> {
    let bind_address = match profile {
        TransportProfile::Direct => None,
        TransportProfile::Protected(protected) => {
            probe.verify(protected)?;
            Some(protected.bind_address)
        }
    };
    if let Some(bind_address) = bind_address
        && bind_address.is_ipv4() != peer.is_ipv4()
    {
        return Err(Error::Transport(format!(
            "cannot bind {bind_address} to UDP {peer}; address families differ"
        )));
    }
    let domain = if peer.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .map_err(io_error("create tracker UDP socket"))?;
    socket
        .set_read_timeout(Some(timeout))
        .map_err(io_error("set tracker UDP read timeout"))?;
    socket
        .set_write_timeout(Some(timeout))
        .map_err(io_error("set tracker UDP write timeout"))?;
    let local = bind_address.unwrap_or_else(|| {
        if peer.is_ipv4() {
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
        }
    });
    socket
        .bind(&SocketAddr::new(local, 0).into())
        .map_err(io_error("bind tracker UDP socket"))?;
    socket.connect(&peer.into()).map_err(|error| {
        Error::Transport(format!(
            "{} tracker UDP connect to {peer} failed: {error}",
            profile_name(profile)
        ))
    })?;
    Ok(socket.into())
}

pub(crate) fn profile_name(profile: &TransportProfile) -> &str {
    match profile {
        TransportProfile::Direct => "direct",
        TransportProfile::Protected(protected) => &protected.label,
    }
}

fn io_error(context: &'static str) -> impl FnOnce(io::Error) -> Error {
    move |error| Error::Transport(format!("{context}: {error}"))
}

impl fmt::Display for TransportProfile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Direct => formatter.write_str("direct"),
            Self::Protected(protected) => write!(
                formatter,
                "{} ({} via {})",
                protected.label, protected.bind_address, protected.interface
            ),
        }
    }
}

/// A test fixture that proves the protected path without host changes.
///
/// The fixture never opens a route or edits a firewall. It only answers whether
/// the simulated tunnel is up, which lets tests prove that a tunnel loss stops
/// peer connects instead of silently falling back to the direct path.
#[derive(Clone)]
pub struct FixtureTunnel {
    up: Arc<std::sync::atomic::AtomicBool>,
    expected: ProtectedTransport,
}

impl FixtureTunnel {
    pub fn new(protected: ProtectedTransport) -> Self {
        Self {
            up: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            expected: protected,
        }
    }

    pub fn lose(&self) {
        self.up.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn restore(&self) {
        self.up.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

impl TunnelProbe for FixtureTunnel {
    fn verify(&self, transport: &ProtectedTransport) -> Result<(), Error> {
        if transport != &self.expected {
            return Err(Error::Transport("fixture profile mismatch".into()));
        }
        if self.up.load(std::sync::atomic::Ordering::SeqCst) {
            Ok(())
        } else {
            Err(Error::Transport(format!(
                "protected transport {} is down",
                transport.label
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    #[test]
    fn fixture_loss_refuses_before_connect() {
        let protected = ProtectedTransport {
            interface: "testwg0".into(),
            bind_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            label: "fixture-vpn".into(),
        };
        let fixture = FixtureTunnel::new(protected.clone());
        let profile = TransportProfile::Protected(protected);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = listener.local_addr().unwrap();
        let stream = connect(&profile, &fixture, peer, Duration::from_millis(100)).unwrap();
        drop(stream);
        fixture.lose();
        let error = connect(&profile, &fixture, peer, Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().contains("down"));
    }

    #[test]
    fn direct_profile_connects_normally() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let peer = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || listener.accept().unwrap());
        let stream = connect(
            &TransportProfile::Direct,
            &SystemTunnelProbe,
            peer,
            Duration::from_secs(1),
        )
        .unwrap();
        drop(stream);
        thread.join().unwrap();
    }
}

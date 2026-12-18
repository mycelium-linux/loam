//! Tracker discovery over the standard HTTP (BEP 3/7/12/23) and UDP (BEP 15)
//! announce protocols. Every request goes through the configured egress
//! profile: a protected profile is verified before name resolution/connect and
//! sockets are bound to the tunnel address. There is no direct fallback.

use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    Error, bencode,
    transport::{self, TransportProfile, TunnelProbe},
};

const UDP_MAGIC: u64 = 0x0000_0417_2710_1980;
const MAX_TRACKER_RESPONSE: usize = 1024 * 1024;
const MAX_TRACKER_PEERS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackerEvent {
    Started,
    Completed,
    Stopped,
}

impl TrackerEvent {
    fn name(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
        }
    }

    fn udp_code(self) -> u32 {
        match self {
            Self::Started => 2,
            Self::Completed => 1,
            Self::Stopped => 3,
        }
    }
}

pub struct AnnounceRequest<'a> {
    pub tracker_url: &'a str,
    pub info_hash: &'a [u8; 20],
    pub peer_id: &'a [u8; 20],
    pub port: u16,
    pub downloaded: u64,
    pub left: u64,
    pub uploaded: u64,
    pub event: TrackerEvent,
    pub max_peers: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerResponse {
    pub tracker: String,
    pub interval: Option<u32>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub peers: Vec<SocketAddr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrackerUrl {
    scheme: TrackerScheme,
    host: String,
    port: u16,
    path_and_query: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackerScheme {
    Http,
    Udp,
}

impl TrackerUrl {
    fn parse(raw: &str) -> Result<Self, Error> {
        let raw = raw.trim();
        if raw.is_empty()
            || raw
                .bytes()
                .any(|byte| byte.is_ascii_control() || byte == b' ')
        {
            return Err(Error::Transport(format!("invalid tracker URL {raw:?}")));
        }
        let (scheme, rest) = if let Some(rest) = raw.strip_prefix("http://") {
            (TrackerScheme::Http, rest)
        } else if let Some(rest) = raw.strip_prefix("udp://") {
            (TrackerScheme::Udp, rest)
        } else if raw.starts_with("https://") {
            return Err(Error::Unsupported(
                "HTTPS trackers are not supported by this bounded HTTP/UDP adapter".into(),
            ));
        } else {
            return Err(Error::Transport(format!(
                "unsupported tracker scheme in {raw:?}"
            )));
        };
        let rest = rest.split('#').next().unwrap_or(rest);
        let (authority, tail) = match rest.find('/') {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(Error::Transport(format!(
                "tracker URL has no plain host: {raw:?}"
            )));
        }
        let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
            let (host, after) = inner
                .split_once(']')
                .ok_or_else(|| Error::Transport(format!("bad IPv6 tracker host {raw:?}")))?;
            let port = if let Some(port) = after.strip_prefix(':') {
                parse_port(port, raw)?
            } else if after.is_empty() {
                80
            } else {
                return Err(Error::Transport(format!("bad tracker authority {raw:?}")));
            };
            (host.to_owned(), port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            if host.contains(':') {
                return Err(Error::Transport(format!(
                    "IPv6 tracker hosts must be bracketed: {raw:?}"
                )));
            }
            (host.to_owned(), parse_port(port, raw)?)
        } else {
            (authority.to_owned(), 80)
        };
        if host.is_empty() {
            return Err(Error::Transport(format!(
                "tracker URL has no host: {raw:?}"
            )));
        }
        let path_and_query = if tail.is_empty() {
            "/".to_owned()
        } else {
            tail.to_owned()
        };
        Ok(Self {
            scheme,
            host,
            port,
            path_and_query,
        })
    }

    fn resolve(
        &self,
        profile: &TransportProfile,
        probe: &dyn TunnelProbe,
    ) -> Result<Vec<SocketAddr>, Error> {
        if let TransportProfile::Protected(protected) = profile {
            // A hostname lookup would use the host resolver before the tunnel
            // can bind the socket. Protected profiles therefore require a
            // literal tracker address; no DNS leak and no direct fallback.
            probe.verify(protected)?;
            let ip = self.host.parse::<IpAddr>().map_err(|_| {
                Error::Transport(format!(
                    "protected transport requires a literal tracker IP, got {:?}",
                    self.host
                ))
            })?;
            return Ok(vec![SocketAddr::new(ip, self.port)]);
        }
        let addresses: Vec<SocketAddr> = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(|error| Error::Transport(format!("resolve tracker {}: {error}", self.host)))?
            .take(8)
            .collect();
        if addresses.is_empty() {
            return Err(Error::Transport(format!(
                "tracker {} resolved to no addresses",
                self.host
            )));
        }
        Ok(addresses)
    }
}

fn parse_port(text: &str, raw: &str) -> Result<u16, Error> {
    let port = text
        .parse::<u16>()
        .map_err(|_| Error::Transport(format!("bad tracker port in {raw:?}")))?;
    if port == 0 {
        return Err(Error::Transport(format!("tracker port 0 in {raw:?}")));
    }
    Ok(port)
}

pub(crate) fn announce(
    request: &AnnounceRequest<'_>,
    profile: &TransportProfile,
    probe: &dyn TunnelProbe,
    timeout: Duration,
) -> Result<TrackerResponse, Error> {
    // Verify once before parsing/resolving anything; each scheme verifies again
    // immediately before opening its socket.
    if let TransportProfile::Protected(protected) = profile {
        probe.verify(protected)?;
    }
    let url = TrackerUrl::parse(request.tracker_url)?;
    let addresses = url.resolve(profile, probe)?;
    let mut last_error = None;
    for address in addresses {
        let result = match url.scheme {
            TrackerScheme::Http => announce_http(&url, address, request, profile, probe, timeout),
            TrackerScheme::Udp => announce_udp(&url, address, request, profile, probe, timeout),
        };
        match result {
            Ok(response) => return Ok(response),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| Error::Transport("no tracker address".into())))
}

fn announce_http(
    url: &TrackerUrl,
    address: SocketAddr,
    request: &AnnounceRequest<'_>,
    profile: &TransportProfile,
    probe: &dyn TunnelProbe,
    timeout: Duration,
) -> Result<TrackerResponse, Error> {
    let mut stream = transport::connect(profile, probe, address, timeout)?;
    let separator = if url.path_and_query.contains('?') {
        '&'
    } else {
        '?'
    };
    let query = format!(
        "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&event={}",
        percent_encode(request.info_hash),
        percent_encode(request.peer_id),
        request.port,
        request.uploaded,
        request.downloaded,
        request.left,
        request.event.name(),
    );
    let host_header = if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port)
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let http_request = format!(
        "GET {}{}{} HTTP/1.1\r\nHost: {}\r\nUser-Agent: fungos-torrent/0.1\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        url.path_and_query, separator, query, host_header
    );
    stream.write_all(http_request.as_bytes())?;
    let body = read_http_body(&mut stream)?;
    parse_http_response(request.tracker_url, &body, request.max_peers)
}

fn read_http_body(stream: &mut impl Read) -> Result<Vec<u8>, Error> {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if bytes.len() + read > MAX_TRACKER_RESPONSE {
                    return Err(Error::Protocol("tracker HTTP response exceeds 1MiB".into()));
                }
                bytes.extend_from_slice(&buffer[..read]);
                if let Some((body_start, content_length)) = http_headers(&bytes)?
                    && content_length.is_some_and(|length| bytes.len() >= body_start + length)
                {
                    break;
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if bytes.is_empty() {
                    return Err(Error::Timeout("tracker HTTP response timed out".into()));
                }
                break;
            }
            Err(error) => return Err(Error::Io(error)),
        }
    }
    let (body_start, content_length) = http_headers(&bytes)?
        .ok_or_else(|| Error::Protocol("truncated tracker HTTP response".into()))?;
    let headers = std::str::from_utf8(&bytes[..body_start])
        .map_err(|_| Error::Protocol("tracker HTTP headers are not utf-8".into()))?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| Error::Protocol("missing tracker HTTP status".into()))?;
    if !(200..300).contains(&status) {
        return Err(Error::Transport(format!("tracker HTTP status {status}")));
    }
    let raw_body = &bytes[body_start..];
    let body = match content_length {
        Some(length) => &raw_body[..length.min(raw_body.len())],
        None => raw_body,
    };
    let headers_lower = headers.to_ascii_lowercase();
    if headers_lower.contains("transfer-encoding: chunked") {
        decode_chunked(body)
    } else {
        Ok(body.to_vec())
    }
}

fn http_headers(bytes: &[u8]) -> Result<Option<(usize, Option<usize>)>, Error> {
    let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
        return Ok(None);
    };
    let body_start = index + 4;
    let headers = std::str::from_utf8(&bytes[..index])
        .map_err(|_| Error::Protocol("tracker HTTP headers are not utf-8".into()))?;
    let mut content_length = None;
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse::<usize>().ok();
        }
    }
    Ok(Some((body_start, content_length)))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") else {
            return Err(Error::Protocol("truncated chunked tracker response".into()));
        };
        let size_text = std::str::from_utf8(&body[..line_end])
            .map_err(|_| Error::Protocol("invalid chunk size".into()))?;
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| Error::Protocol("invalid chunk size".into()))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err(Error::Protocol("truncated chunk data".into()));
        }
        out.extend_from_slice(&body[..size]);
        if &body[size..size + 2] != b"\r\n" {
            return Err(Error::Protocol("bad chunk terminator".into()));
        }
        body = &body[size + 2..];
    }
}

fn parse_http_response(
    tracker: &str,
    body: &[u8],
    max_peers: usize,
) -> Result<TrackerResponse, Error> {
    let parsed = bencode::parse(body)?;
    if parsed.as_dict().is_none() {
        return Err(Error::Protocol(
            "tracker response is not a dictionary".into(),
        ));
    }
    if let Some(reason) = parsed
        .get(b"failure reason")
        .and_then(bencode::Spanned::as_bytes)
    {
        return Ok(TrackerResponse {
            tracker: tracker.to_owned(),
            interval: None,
            seeders: None,
            leechers: None,
            peers: Vec::new(),
        })
        .and_then(|_| {
            Err(Error::Transport(format!(
                "tracker failure: {}",
                String::from_utf8_lossy(reason)
            )))
        });
    }
    let interval = parsed
        .get(b"interval")
        .and_then(bencode::Spanned::as_int)
        .and_then(|value| u32::try_from(value).ok());
    let seeders =
        response_count(&parsed, b"complete").or_else(|| response_count(&parsed, b"seeders"));
    let leechers =
        response_count(&parsed, b"incomplete").or_else(|| response_count(&parsed, b"leechers"));
    let mut peers = Vec::new();
    if let Some(value) = parsed.get(b"peers") {
        match &value.value {
            bencode::Value::Bytes(bytes) => parse_compact_peers(bytes, false, &mut peers),
            bencode::Value::List(list) => {
                for entry in list {
                    let Some(ip) = entry.get(b"ip").and_then(bencode::Spanned::as_bytes) else {
                        continue;
                    };
                    let Some(port) = entry
                        .get(b"port")
                        .and_then(bencode::Spanned::as_int)
                        .and_then(|port| u16::try_from(port).ok())
                    else {
                        continue;
                    };
                    if port == 0 {
                        continue;
                    }
                    if let Some(ip) = std::str::from_utf8(ip)
                        .ok()
                        .and_then(|ip| ip.parse::<IpAddr>().ok())
                    {
                        peers.push(SocketAddr::new(ip, port));
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(value) = parsed.get(b"peers6").and_then(bencode::Spanned::as_bytes) {
        parse_compact_peers(value, true, &mut peers);
    }
    Ok(TrackerResponse {
        tracker: tracker.to_owned(),
        interval,
        seeders,
        leechers,
        peers: normalize_peers(peers, max_peers),
    })
}

fn response_count(parsed: &bencode::Spanned, key: &[u8]) -> Option<u32> {
    parsed
        .get(key)
        .and_then(bencode::Spanned::as_int)
        .and_then(|value| u32::try_from(value).ok())
}

fn parse_compact_peers(bytes: &[u8], ipv6: bool, out: &mut Vec<SocketAddr>) {
    if ipv6 {
        for chunk in bytes.as_chunks::<18>().0 {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&chunk[..16]);
            let port = u16::from_be_bytes([chunk[16], chunk[17]]);
            if port != 0 {
                out.push(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port));
            }
        }
    } else {
        for chunk in bytes.as_chunks::<6>().0 {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            if port != 0 {
                out.push(SocketAddr::new(IpAddr::V4(ip), port));
            }
        }
    }
}

fn normalize_peers(mut peers: Vec<SocketAddr>, max_peers: usize) -> Vec<SocketAddr> {
    peers.sort();
    peers.dedup();
    let max = max_peers.clamp(1, MAX_TRACKER_PEERS);
    peers.truncate(max);
    peers
}

fn announce_udp(
    url: &TrackerUrl,
    address: SocketAddr,
    request: &AnnounceRequest<'_>,
    profile: &TransportProfile,
    probe: &dyn TunnelProbe,
    timeout: Duration,
) -> Result<TrackerResponse, Error> {
    let socket = transport::connect_udp(profile, probe, address, timeout)?;
    let transaction = transaction_id();
    let mut connect = Vec::with_capacity(16);
    connect.extend_from_slice(&UDP_MAGIC.to_be_bytes());
    connect.extend_from_slice(&0u32.to_be_bytes());
    connect.extend_from_slice(&transaction.to_be_bytes());
    socket.send(&connect)?;
    let mut response = [0u8; 2048];
    let read = socket.recv(&mut response)?;
    if read < 16 {
        return Err(Error::Protocol("short UDP tracker connect response".into()));
    }
    let action = u32::from_be_bytes(response[0..4].try_into().unwrap());
    let got_transaction = u32::from_be_bytes(response[4..8].try_into().unwrap());
    if action != 0 || got_transaction != transaction {
        return Err(Error::Protocol(format!(
            "UDP tracker connect response action={action} tx={got_transaction}"
        )));
    }
    let connection_id = u64::from_be_bytes(response[8..16].try_into().unwrap());

    let announce_transaction = transaction.wrapping_add(1);
    let mut announce = Vec::with_capacity(98);
    announce.extend_from_slice(&connection_id.to_be_bytes());
    announce.extend_from_slice(&1u32.to_be_bytes());
    announce.extend_from_slice(&announce_transaction.to_be_bytes());
    announce.extend_from_slice(request.info_hash);
    announce.extend_from_slice(request.peer_id);
    announce.extend_from_slice(&request.downloaded.to_be_bytes());
    announce.extend_from_slice(&request.left.to_be_bytes());
    announce.extend_from_slice(&request.uploaded.to_be_bytes());
    announce.extend_from_slice(&request.event.udp_code().to_be_bytes());
    announce.extend_from_slice(&0u32.to_be_bytes()); // IP: let tracker use source
    announce.extend_from_slice(&transaction_id().to_be_bytes()); // key
    announce.extend_from_slice(&(-1i32).to_be_bytes()); // num_want default
    announce.extend_from_slice(&request.port.to_be_bytes());
    socket.send(&announce)?;
    let read = socket.recv(&mut response)?;
    if read < 20 {
        return Err(Error::Protocol(
            "short UDP tracker announce response".into(),
        ));
    }
    let action = u32::from_be_bytes(response[0..4].try_into().unwrap());
    let got_transaction = u32::from_be_bytes(response[4..8].try_into().unwrap());
    if action == 3 {
        let reason = String::from_utf8_lossy(&response[8..read]);
        return Err(Error::Transport(format!("UDP tracker failure: {reason}")));
    }
    if action != 1 || got_transaction != announce_transaction {
        return Err(Error::Protocol(format!(
            "UDP tracker announce response action={action} tx={got_transaction}"
        )));
    }
    let interval = u32::from_be_bytes(response[8..12].try_into().unwrap());
    let leechers = u32::from_be_bytes(response[12..16].try_into().unwrap());
    let seeders = u32::from_be_bytes(response[16..20].try_into().unwrap());
    let mut peers = Vec::new();
    parse_compact_peers(&response[20..read], false, &mut peers);
    Ok(TrackerResponse {
        tracker: url_string(url),
        interval: Some(interval),
        seeders: Some(seeders),
        leechers: Some(leechers),
        peers: normalize_peers(peers, request.max_peers),
    })
}

fn url_string(url: &TrackerUrl) -> String {
    match url.scheme {
        TrackerScheme::Http => format!("http://{}:{}{}", url.host, url.port, url.path_and_query),
        TrackerScheme::Udp => format!("udp://{}:{}", url.host, url.port),
    }
}

fn transaction_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    ((nanos ^ (std::process::id() as u64).wrapping_mul(0x9e37_79b9)) & 0xffff_ffff) as u32
}

fn percent_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 3);
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_and_udp_tracker_urls() {
        let http = TrackerUrl::parse("http://127.0.0.1:8080/announce?x=1").unwrap();
        assert_eq!(http.scheme, TrackerScheme::Http);
        assert_eq!(http.host, "127.0.0.1");
        assert_eq!(http.port, 8080);
        assert_eq!(http.path_and_query, "/announce?x=1");
        let udp = TrackerUrl::parse("udp://[::1]:6969").unwrap();
        assert_eq!(udp.scheme, TrackerScheme::Udp);
        assert_eq!(udp.host, "::1");
        assert_eq!(udp.port, 6969);
        assert!(matches!(
            TrackerUrl::parse("https://tracker.example/announce"),
            Err(Error::Unsupported(_))
        ));
        assert!(matches!(
            TrackerUrl::parse("udp://user:pass@tracker.example:6969"),
            Err(Error::Transport(_))
        ));
    }

    #[test]
    fn parses_compact_and_dictionary_peer_responses() {
        let compact = bencode::encoded(&bencode::dict([
            (b"interval".to_vec(), bencode::int(1800)),
            (b"complete".to_vec(), bencode::int(3)),
            (
                b"peers".to_vec(),
                bencode::bytes(vec![127, 0, 0, 1, 0x1a, 0xe1]),
            ),
        ]));
        let response = parse_http_response("http://t", &compact, 8).unwrap();
        assert_eq!(response.interval, Some(1800));
        assert_eq!(response.seeders, Some(3));
        assert_eq!(response.peers, vec!["127.0.0.1:6881".parse().unwrap()]);

        let dict = bencode::encoded(&bencode::dict([(
            b"peers".to_vec(),
            bencode::Value::List(vec![bencode::Spanned {
                value: bencode::dict([
                    (b"ip".to_vec(), bencode::bytes(b"127.0.0.1".to_vec())),
                    (b"port".to_vec(), bencode::int(6882)),
                ]),
                start: 0,
                end: 0,
            }]),
        )]));
        let response = parse_http_response("http://t", &dict, 8).unwrap();
        assert_eq!(response.peers, vec!["127.0.0.1:6882".parse().unwrap()]);
    }
}

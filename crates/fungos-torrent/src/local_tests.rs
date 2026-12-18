//! Local-only swarm tests. A seed speaks the same peer wire the adapter does;
//! no public tracker, DHT, route change or firewall change is involved.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use sha1::{Digest, Sha1};

use crate::{
    AcquisitionManager, AcquisitionOptions, AcquisitionPhase, ContentRegistrar, DurabilityClass,
    Error, FixtureTunnel, ManagerConfig, ProtectedTransport, RegisterOutcome, SourceProvenance,
    TransportProfile, bencode, hex, parse_magnet, parse_torrent,
};
use fungos_content::ContentId;

const PIECE_LENGTH: u32 = 32 * 1024;

fn payload() -> Vec<u8> {
    let mut state = 0x1234_5678u32;
    (0..100_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect()
}

fn torrent(payload: &[u8], name: &str) -> (Vec<u8>, [u8; 20], Vec<u8>) {
    let mut pieces = Vec::new();
    for chunk in payload.chunks(PIECE_LENGTH as usize) {
        pieces.extend_from_slice(Sha1::digest(chunk).as_slice());
    }
    let info = bencode::dict([
        (b"length".to_vec(), bencode::int(payload.len() as i64)),
        (b"name".to_vec(), bencode::bytes(name.as_bytes().to_vec())),
        (
            b"piece length".to_vec(),
            bencode::int(i64::from(PIECE_LENGTH)),
        ),
        (b"pieces".to_vec(), bencode::bytes(pieces)),
    ]);
    let info_bytes = bencode::encoded(&info);
    let info_hash: [u8; 20] = Sha1::digest(&info_bytes).into();
    let root = bencode::dict([(b"info".to_vec(), info)]);
    (bencode::encoded(&root), info_hash, info_bytes)
}

fn torrent_with_tracker(
    payload: &[u8],
    name: &str,
    announce: Option<&str>,
) -> (Vec<u8>, [u8; 20], Vec<u8>) {
    let mut pieces = Vec::new();
    for chunk in payload.chunks(PIECE_LENGTH as usize) {
        pieces.extend_from_slice(Sha1::digest(chunk).as_slice());
    }
    let info = bencode::dict([
        (b"length".to_vec(), bencode::int(payload.len() as i64)),
        (b"name".to_vec(), bencode::bytes(name.as_bytes().to_vec())),
        (
            b"piece length".to_vec(),
            bencode::int(i64::from(PIECE_LENGTH)),
        ),
        (b"pieces".to_vec(), bencode::bytes(pieces)),
    ]);
    let info_bytes = bencode::encoded(&info);
    let info_hash: [u8; 20] = Sha1::digest(&info_bytes).into();
    let mut entries = vec![(b"info".to_vec(), info)];
    if let Some(announce) = announce {
        entries.push((
            b"announce".to_vec(),
            bencode::bytes(announce.as_bytes().to_vec()),
        ));
    }
    let root = bencode::dict(entries);
    (bencode::encoded(&root), info_hash, info_bytes)
}

fn multi_torrent(
    files: &[(&str, Vec<u8>)],
    announce: Option<&str>,
) -> (Vec<u8>, [u8; 20], Vec<u8>, Vec<u8>) {
    let mut payload = Vec::new();
    let mut file_entries = Vec::new();
    for (path, bytes) in files {
        payload.extend_from_slice(bytes);
        let components = path
            .split('/')
            .map(|component| bencode::Spanned {
                value: bencode::bytes(component.as_bytes().to_vec()),
                start: 0,
                end: 0,
            })
            .collect();
        file_entries.push(bencode::Spanned {
            value: bencode::dict([
                (b"length".to_vec(), bencode::int(bytes.len() as i64)),
                (b"path".to_vec(), bencode::Value::List(components)),
            ]),
            start: 0,
            end: 0,
        });
    }
    let mut pieces = Vec::new();
    for chunk in payload.chunks(PIECE_LENGTH as usize) {
        pieces.extend_from_slice(Sha1::digest(chunk).as_slice());
    }
    let info = bencode::dict([
        (b"files".to_vec(), bencode::Value::List(file_entries)),
        (b"name".to_vec(), bencode::bytes(b"bundle".to_vec())),
        (
            b"piece length".to_vec(),
            bencode::int(i64::from(PIECE_LENGTH)),
        ),
        (b"pieces".to_vec(), bencode::bytes(pieces)),
    ]);
    let info_bytes = bencode::encoded(&info);
    let info_hash: [u8; 20] = Sha1::digest(&info_bytes).into();
    let mut entries = vec![(b"info".to_vec(), info)];
    if let Some(announce) = announce {
        entries.push((
            b"announce".to_vec(),
            bencode::bytes(announce.as_bytes().to_vec()),
        ));
    }
    let root = bencode::dict(entries);
    (bencode::encoded(&root), info_hash, info_bytes, payload)
}

fn compact_peer(addr: SocketAddr) -> Vec<u8> {
    match addr.ip() {
        std::net::IpAddr::V4(ip) => {
            let mut bytes = ip.octets().to_vec();
            bytes.extend_from_slice(&addr.port().to_be_bytes());
            bytes
        }
        std::net::IpAddr::V6(ip) => {
            let mut bytes = ip.octets().to_vec();
            bytes.extend_from_slice(&addr.port().to_be_bytes());
            bytes
        }
    }
}

struct HttpTracker {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    events: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HttpTracker {
    fn start(peer: SocketAddr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let requests_thread = Arc::clone(&requests);
        let events_thread = Arc::clone(&events);
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut request = Vec::new();
                        let mut buffer = [0u8; 1024];
                        loop {
                            match stream.read(&mut buffer) {
                                Ok(0) => break,
                                Ok(read) => {
                                    request.extend_from_slice(&buffer[..read]);
                                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        let text = String::from_utf8_lossy(&request).into_owned();
                        requests_thread.lock().unwrap().push(text.clone());
                        if let Some(event) = text
                            .split_whitespace()
                            .nth(1)
                            .and_then(|path| path.split("event=").nth(1))
                            .map(|value| value.split('&').next().unwrap_or("").to_owned())
                        {
                            events_thread.lock().unwrap().push(event);
                        }
                        let body = bencode::encoded(&bencode::dict([
                            (b"interval".to_vec(), bencode::int(1800)),
                            (b"complete".to_vec(), bencode::int(1)),
                            (b"incomplete".to_vec(), bencode::int(0)),
                            (b"peers".to_vec(), bencode::bytes(compact_peer(peer))),
                        ]));
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("http://127.0.0.1:{}/announce", addr.port()),
            requests,
            events,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for HttpTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct UdpTracker {
    url: String,
    events: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl UdpTracker {
    fn start(peer: SocketAddr) -> Self {
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let addr = socket.local_addr().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let events_thread = Arc::clone(&events);
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while !stop_thread.load(Ordering::SeqCst) {
                match socket.recv_from(&mut buffer) {
                    Ok((read, from)) => {
                        if read == 16
                            && u64::from_be_bytes(buffer[0..8].try_into().unwrap()) == 0x41727101980
                            && u32::from_be_bytes(buffer[8..12].try_into().unwrap()) == 0
                        {
                            let tx = &buffer[12..16];
                            let mut response = Vec::with_capacity(16);
                            response.extend_from_slice(&0u32.to_be_bytes());
                            response.extend_from_slice(tx);
                            response.extend_from_slice(&0x1122_3344_5566_7788u64.to_be_bytes());
                            let _ = socket.send_to(&response, from);
                        } else if read >= 98
                            && u32::from_be_bytes(buffer[8..12].try_into().unwrap()) == 1
                        {
                            let tx = &buffer[12..16];
                            let event_code = u32::from_be_bytes(buffer[80..84].try_into().unwrap());
                            let event = match event_code {
                                1 => "completed",
                                2 => "started",
                                3 => "stopped",
                                _ => "none",
                            };
                            events_thread.lock().unwrap().push(event.to_owned());
                            let mut response = Vec::new();
                            response.extend_from_slice(&1u32.to_be_bytes());
                            response.extend_from_slice(tx);
                            response.extend_from_slice(&1800u32.to_be_bytes());
                            response.extend_from_slice(&0u32.to_be_bytes());
                            response.extend_from_slice(&1u32.to_be_bytes());
                            response.extend_from_slice(&compact_peer(peer));
                            let _ = socket.send_to(&response, from);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url: format!("udp://127.0.0.1:{}", addr.port()),
            events,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for UdpTracker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
struct Seed {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accepts: Arc<AtomicUsize>,
    handle: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
}

impl Seed {
    fn start(payload: Vec<u8>, info_bytes: Vec<u8>, piece_delay: Duration) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let accepts = Arc::new(AtomicUsize::new(0));
        let stop_for_thread = Arc::clone(&stop);
        let accepts_for_thread = Arc::clone(&accepts);
        let payload = Arc::new(payload);
        let info_bytes = Arc::new(info_bytes);
        let handle = thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        accepts_for_thread.fetch_add(1, Ordering::SeqCst);
                        let payload = Arc::clone(&payload);
                        let info_bytes = Arc::clone(&info_bytes);
                        thread::spawn(move || {
                            let _ = serve(stream, payload, info_bytes, piece_delay);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            stop,
            accepts,
            handle: Arc::new(Mutex::new(Some(handle))),
        }
    }
}

impl Drop for Seed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

fn serve(
    mut stream: TcpStream,
    payload: Arc<Vec<u8>>,
    info_bytes: Arc<Vec<u8>>,
    piece_delay: Duration,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut handshake = [0u8; 68];
    stream.read_exact(&mut handshake)?;
    if handshake[0] != 19 || &handshake[1..20] != b"BitTorrent protocol" {
        return Ok(());
    }
    let info_hash = &handshake[28..48];
    let mut response = Vec::with_capacity(68);
    response.push(19);
    response.extend_from_slice(b"BitTorrent protocol");
    let mut reserved = [0u8; 8];
    reserved[5] = 0x10;
    response.extend_from_slice(&reserved);
    response.extend_from_slice(info_hash);
    response.extend_from_slice(b"-SEED01-000000000000");
    stream.write_all(&response)?;
    let piece_count = payload.len().div_ceil(PIECE_LENGTH as usize);
    let mut bitfield = vec![0u8; piece_count.div_ceil(8)];
    for index in 0..piece_count {
        bitfield[index / 8] |= 0x80 >> (index % 8);
    }
    send(&mut stream, 5, &bitfield)?;
    loop {
        let Some((id, body)) = read_frame(&mut stream)? else {
            return Ok(());
        };
        match id {
            0 => {}
            2 => send(&mut stream, 1, &[])?,
            6 if body.len() >= 12 => {
                let index = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
                let begin = u32::from_be_bytes([body[4], body[5], body[6], body[7]]) as usize;
                let length = u32::from_be_bytes([body[8], body[9], body[10], body[11]]) as usize;
                if piece_delay > Duration::ZERO {
                    thread::sleep(piece_delay);
                }
                let offset = index * PIECE_LENGTH as usize + begin;
                let end = (offset + length).min(payload.len());
                let mut response = Vec::with_capacity(8 + end.saturating_sub(offset));
                response.extend_from_slice(&(index as u32).to_be_bytes());
                response.extend_from_slice(&(begin as u32).to_be_bytes());
                response.extend_from_slice(&payload[offset..end]);
                send(&mut stream, 7, &response)?;
            }
            20 if !body.is_empty() => {
                let extension = body[0];
                if extension == 0 {
                    let reply = bencode::dict([
                        (
                            b"m".to_vec(),
                            bencode::dict([(b"ut_metadata".to_vec(), bencode::int(1))]),
                        ),
                        (
                            b"metadata_size".to_vec(),
                            bencode::int(info_bytes.len() as i64),
                        ),
                    ]);
                    let mut payload = vec![0u8];
                    payload.extend_from_slice(&bencode::encoded(&reply));
                    send(&mut stream, 20, &payload)?;
                } else if extension == 1 {
                    let (request, _) = bencode::parse_prefix(&body[1..]).unwrap();
                    let piece = request
                        .get(b"piece")
                        .and_then(|value| value.as_int())
                        .unwrap_or(0) as usize;
                    let offset = piece * 16 * 1024;
                    let end = (offset + 16 * 1024).min(info_bytes.len());
                    let header = bencode::dict([
                        (b"msg_type".to_vec(), bencode::int(1)),
                        (b"piece".to_vec(), bencode::int(piece as i64)),
                        (
                            b"total_size".to_vec(),
                            bencode::int(info_bytes.len() as i64),
                        ),
                    ]);
                    let mut response = vec![1u8];
                    response.extend_from_slice(&bencode::encoded(&header));
                    response.extend_from_slice(&info_bytes[offset..end]);
                    send(&mut stream, 20, &response)?;
                }
            }
            _ => {}
        }
    }
}

fn send(stream: &mut TcpStream, id: u8, payload: &[u8]) -> std::io::Result<()> {
    let mut frame = Vec::with_capacity(payload.len() + 5);
    frame.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    frame.push(id);
    frame.extend_from_slice(payload);
    stream.write_all(&frame)
}

fn read_frame(stream: &mut TcpStream) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut length = [0u8; 4];
    if stream.read_exact(&mut length).is_err() {
        return Ok(None);
    }
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 {
        return Ok(Some((255, Vec::new())));
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body)?;
    Ok(Some((body[0], body[1..].to_vec())))
}

type RecordedRegistration = (String, Vec<u8>, ContentId, SourceProvenance);

#[derive(Clone, Default)]
struct RecordingRegistrar {
    records: Arc<Mutex<Vec<RecordedRegistration>>>,
}

impl ContentRegistrar for RecordingRegistrar {
    fn register(
        &self,
        path: &str,
        staged_file: &std::path::Path,
        content_id: &ContentId,
        _media_type: &str,
        provenance: &SourceProvenance,
    ) -> Result<RegisterOutcome, Error> {
        let bytes = std::fs::read(staged_file)?;
        assert_eq!(&ContentId::from_bytes(&bytes), content_id);
        self.records.lock().unwrap().push((
            path.to_owned(),
            bytes,
            content_id.clone(),
            provenance.clone(),
        ));
        Ok(RegisterOutcome {
            path: path.to_owned(),
            content_id: content_id.clone(),
        })
    }
}

fn manager(staging: &std::path::Path, registrar: RecordingRegistrar) -> AcquisitionManager {
    let mut config = ManagerConfig::new(staging);
    config.max_active = 1;
    config.registrar = Arc::new(registrar);
    AcquisitionManager::new(config)
}

fn wait_for_downloaded(manager: &AcquisitionManager, id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let status = manager.status(id).unwrap();
        if status.downloaded_bytes > 0 {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("job {id} never verified a piece");
}

fn wait_for(
    manager: &AcquisitionManager,
    id: &str,
    predicate: impl Fn(AcquisitionPhase) -> bool,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate(manager.status(id).unwrap().phase) {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("job {id} stayed {:?}", manager.status(id).unwrap().phase);
}

#[test]
fn torrent_download_verifies_and_registers() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "payload.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let options = AcquisitionOptions::new("/library/payload.bin")
        .with_peer(seed.addr)
        .with_license("CC0-1.0");
    let id = manager.add_torrent(&torrent_bytes, options).unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(status.content_id, Some(ContentId::from_bytes(&payload)));
    assert_eq!(status.verified_pieces, status.piece_count);
    let records = registrar.records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].1, payload);
    assert_eq!(records[0].0, "/library/payload.bin");
    assert_eq!(records[0].3.license.as_deref(), Some("CC0-1.0"));
    assert_eq!(records[0].3.durability, DurabilityClass::D1);
}

#[test]
fn magnet_download_uses_peer_metadata_exchange() {
    let payload = payload();
    let (torrent_bytes, info_hash, info_bytes) = torrent(&payload, "magnet.bin");
    let meta = parse_torrent(&torrent_bytes).unwrap();
    assert_eq!(meta.info_hash, info_hash);
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let uri = format!(
        "magnet:?xt=urn:btih:{}&dn=magnet.bin&x.pe={}",
        hex::encode(&info_hash),
        seed.addr
    );
    let parsed = parse_magnet(&uri).unwrap();
    assert_eq!(parsed.info_hash, info_hash);
    assert_eq!(parsed.peers, vec![seed.addr]);
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_magnet(&uri, AcquisitionOptions::new("/library/magnet.bin"))
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(status.content_id, Some(ContentId::from_bytes(&payload)));
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
}

#[test]
fn pause_keeps_verified_pieces_and_resume_finishes() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "pause.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::from_millis(15));
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/pause.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    wait_for_downloaded(&manager, &id, Duration::from_secs(2));
    manager.pause(&id).unwrap();
    let paused = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(paused.phase, AcquisitionPhase::Paused);
    assert!(paused.downloaded_bytes > 0);
    let state = paused.provenance.partial_state.as_ref().unwrap();
    assert!(state.is_file(), "partial state should be journaled");
    let verified_before = paused.verified_pieces;

    manager.resume(&id).unwrap();
    let complete = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(complete.phase, AcquisitionPhase::Complete, "{complete:?}");
    assert_eq!(complete.verified_pieces, complete.piece_count);
    assert!(complete.verified_pieces >= verified_before);
}

#[test]
fn cancel_removes_partial_staging() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "cancel.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::from_millis(30));
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/cancel.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    wait_for_downloaded(&manager, &id, Duration::from_secs(2));
    manager.cancel(&id).unwrap();
    let cancelled = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(cancelled.phase, AcquisitionPhase::Cancelled);
    assert!(registrar.records.lock().unwrap().is_empty());
    assert!(!root.join(&id).exists(), "cancel should remove staging dir");
}

#[test]
fn active_jobs_are_bounded() {
    let first = payload();
    let second: Vec<u8> = payload().into_iter().rev().collect();
    let (first_bytes, _first_hash, first_info) = torrent(&first, "first.bin");
    let (second_bytes, _second_hash, _second_info) = torrent(&second, "second.bin");
    let seed = Seed::start(first.clone(), first_info, Duration::from_millis(20));
    // A second seed is not needed for the second job: it stays queued while the
    // first job holds the only slot.
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar);
    let first_id = manager
        .add_torrent(
            &first_bytes,
            AcquisitionOptions::new("/library/first.bin").with_peer(seed.addr),
        )
        .unwrap();
    let second_id = manager
        .add_torrent(
            &second_bytes,
            AcquisitionOptions::new("/library/second.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start(&first_id).unwrap();
    assert!(matches!(
        manager.start(&second_id),
        Err(Error::Capacity { max_active: 1 })
    ));
    assert_eq!(
        manager.status(&second_id).unwrap().phase,
        AcquisitionPhase::Queued
    );
    let first_status = manager.wait(&first_id, Duration::from_secs(10)).unwrap();
    assert_eq!(first_status.phase, AcquisitionPhase::Complete);
    // The second job stayed queued for the whole first download; it was never
    // started concurrently despite being ready.
    assert_eq!(
        manager.status(&second_id).unwrap().phase,
        AcquisitionPhase::Queued
    );
}

#[test]
fn protected_profile_fails_closed_when_tunnel_is_absent() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "vpn.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    fixture.lose();
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/vpn.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Failed);
    assert!(status.detail.unwrap().contains("protected transport"));
    assert_eq!(seed.accepts.load(Ordering::SeqCst), 0);
    assert!(registrar.records.lock().unwrap().is_empty());
    assert!(!root.join(&id).join("vpn.bin").exists());
}

#[test]
fn protected_profile_downloads_when_fixture_tunnel_is_up() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "vpn-up.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/vpn-up.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
}

#[test]
fn protected_profile_stops_when_tunnel_is_lost_mid_download() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "vpn-loss.bin");
    let seed = Seed::start(payload, info_bytes, Duration::from_millis(30));
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture.clone());
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/vpn-loss.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    wait_for(
        &manager,
        &id,
        |phase| phase == AcquisitionPhase::Downloading,
        Duration::from_secs(2),
    );
    thread::sleep(Duration::from_millis(40));
    fixture.lose();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Failed);
    assert!(status.detail.unwrap().contains("protected transport"));
    assert!(status.downloaded_bytes < status.total_bytes);
    assert!(registrar.records.lock().unwrap().is_empty());
    assert!(seed.accepts.load(Ordering::SeqCst) >= 1);
}

#[test]
fn http_tracker_announces_started_and_completed() {
    let payload = payload();
    let seed = Seed::start(
        payload.clone(),
        {
            let (_, _, info) = torrent_with_tracker(&payload, "tracked-http.bin", None);
            info
        },
        Duration::ZERO,
    );
    let tracker = HttpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "tracked-http.bin", Some(&tracker.url));
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/tracked-http.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
    let events = tracker.events.lock().unwrap();
    assert!(events.contains(&"started".to_owned()), "{events:?}");
    assert!(events.contains(&"completed".to_owned()), "{events:?}");
    let requests = tracker.requests.lock().unwrap();
    assert!(requests[0].contains("compact=1"));
    assert!(requests[0].contains("info_hash=%"));
}

#[test]
fn udp_tracker_announces_started_and_completed() {
    let payload = payload();
    let (_, _, info) = torrent_with_tracker(&payload, "tracked-udp.bin", None);
    let seed = Seed::start(payload.clone(), info, Duration::ZERO);
    let tracker = UdpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "tracked-udp.bin", Some(&tracker.url));
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/tracked-udp.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
    let events = tracker.events.lock().unwrap();
    assert!(events.contains(&"started".to_owned()), "{events:?}");
    assert!(events.contains(&"completed".to_owned()), "{events:?}");
}

#[test]
fn protected_tracker_fails_closed_when_tunnel_is_lost() {
    let payload = payload();
    let (_, _, info) = torrent_with_tracker(&payload, "protected-tracker.bin", None);
    let seed = Seed::start(payload.clone(), info, Duration::ZERO);
    let tracker = HttpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "protected-tracker.bin", Some(&tracker.url));
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    fixture.lose();
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/protected-tracker.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Failed);
    assert!(tracker.requests.lock().unwrap().is_empty());
    assert_eq!(seed.accepts.load(Ordering::SeqCst), 0);
    assert!(registrar.records.lock().unwrap().is_empty());
}

#[test]
fn multi_file_torrent_maps_pieces_and_registers_safe_paths() {
    let whole = payload();
    let split = 40_000;
    let files = vec![
        ("dir/a.bin", whole[..split].to_vec()),
        ("b.bin", whole[split..].to_vec()),
    ];
    let (torrent_bytes, _hash, info_bytes, concatenated) = multi_torrent(&files, None);
    assert_eq!(concatenated, whole);
    let seed = Seed::start(concatenated.clone(), info_bytes, Duration::ZERO);
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let manager = manager(&root, registrar.clone());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/multi").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(
        status.content_id,
        Some(ContentId::from_bytes(&concatenated))
    );
    assert_eq!(status.files.len(), 2);
    assert_eq!(status.files[0].path, "/library/multi/dir/a.bin");
    assert_eq!(status.files[1].path, "/library/multi/b.bin");
    assert_eq!(
        status.files[0].content_id,
        ContentId::from_bytes(&files[0].1)
    );
    assert_eq!(
        status.files[1].content_id,
        ContentId::from_bytes(&files[1].1)
    );
    let records = registrar.records.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].0, "/library/multi/dir/a.bin");
    assert_eq!(records[0].1, files[0].1);
    assert_eq!(records[1].0, "/library/multi/b.bin");
    assert_eq!(records[1].1, files[1].1);
}

#[test]
fn unsafe_multi_file_path_is_rejected_before_download() {
    let files = vec![bencode::Spanned {
        value: bencode::dict([
            (b"length".to_vec(), bencode::int(1)),
            (
                b"path".to_vec(),
                bencode::Value::List(vec![bencode::Spanned {
                    value: bencode::bytes(b"..".to_vec()),
                    start: 0,
                    end: 0,
                }]),
            ),
        ]),
        start: 0,
        end: 0,
    }];
    let info = bencode::dict([
        (b"files".to_vec(), bencode::Value::List(files)),
        (b"name".to_vec(), bencode::bytes(b"bad".to_vec())),
        (b"piece length".to_vec(), bencode::int(1)),
        (b"pieces".to_vec(), bencode::bytes(vec![0u8; 20])),
    ]);
    let root = bencode::dict([(b"info".to_vec(), info)]);
    let bytes = bencode::encoded(&root);
    let manager = manager(&tempdir(), RecordingRegistrar::default());
    let error = manager
        .add_torrent(&bytes, AcquisitionOptions::new("/library/bad"))
        .unwrap_err();
    assert!(matches!(error, Error::InvalidTorrent(_)), "{error:?}");
}

#[test]
fn cancel_announces_stopped_to_tracker() {
    let payload = payload();
    let (_, _, info) = torrent_with_tracker(&payload, "stopped.bin", None);
    let seed = Seed::start(payload.clone(), info, Duration::from_millis(30));
    let tracker = HttpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "stopped.bin", Some(&tracker.url));
    let root = tempdir();
    let manager = manager(&root, RecordingRegistrar::default());
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/stopped.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    wait_for_downloaded(&manager, &id, Duration::from_secs(2));
    manager.cancel(&id).unwrap();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Cancelled);
    let events = tracker.events.lock().unwrap();
    assert!(events.contains(&"started".to_owned()), "{events:?}");
    assert!(events.contains(&"stopped".to_owned()), "{events:?}");
}

#[test]
fn protected_udp_tracker_fails_closed_when_tunnel_is_lost() {
    let payload = payload();
    let (_, _, info) = torrent_with_tracker(&payload, "protected-udp.bin", None);
    let seed = Seed::start(payload.clone(), info, Duration::ZERO);
    let tracker = UdpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "protected-udp.bin", Some(&tracker.url));
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    fixture.lose();
    let root = tempdir();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(RecordingRegistrar::default());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/protected-udp.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Failed);
    assert!(tracker.events.lock().unwrap().is_empty());
    assert_eq!(seed.accepts.load(Ordering::SeqCst), 0);
}

#[test]
fn protected_http_tracker_discovers_peer_when_tunnel_is_up() {
    let payload = payload();
    let (_, _, info) = torrent_with_tracker(&payload, "protected-up.bin", None);
    let seed = Seed::start(payload.clone(), info, Duration::ZERO);
    let tracker = HttpTracker::start(seed.addr);
    let (torrent_bytes, _hash, _info) =
        torrent_with_tracker(&payload, "protected-up.bin", Some(&tracker.url));
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Protected(protected);
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/protected-up.bin"),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
    assert!(
        tracker
            .events
            .lock()
            .unwrap()
            .contains(&"started".to_owned())
    );
}

#[test]
fn persistent_queue_survives_restart_with_pause_resume_and_dedupe() {
    let payload = payload();
    let (torrent_bytes, info_hash, info_bytes) = torrent(&payload, "persist.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::from_millis(15));
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.registrar = Arc::new(registrar.clone());
    let options = AcquisitionOptions::new("/library/persist.bin")
        .with_peer(seed.addr)
        .with_durability(DurabilityClass::D2)
        .with_transport(TransportProfile::Direct);
    let id = {
        let manager = AcquisitionManager::new(config.clone());
        let id = manager.add_torrent(&torrent_bytes, options).unwrap();
        manager.start_pending().unwrap();
        wait_for_downloaded(&manager, &id, Duration::from_secs(2));
        manager.pause(&id).unwrap();
        let paused = manager.wait(&id, Duration::from_secs(5)).unwrap();
        assert_eq!(paused.phase, AcquisitionPhase::Paused);
        assert_eq!(paused.provenance.durability, DurabilityClass::D2);
        assert!(paused.provenance.transport_profile.contains("direct"));
        assert!(paused.downloaded_bytes > 0);
        id
    };
    // A fresh process sees the same queued record and dedupes by infohash.
    let restored = AcquisitionManager::new(config.clone());
    let status = restored.status(&id).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Paused);
    assert_eq!(status.provenance.durability, DurabilityClass::D2);
    let duplicate = restored
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/other.bin"),
        )
        .unwrap_err();
    assert!(
        matches!(duplicate, Error::AlreadyExists(ref existing) if existing == &hex::encode(&info_hash))
    );
    restored.resume(&id).unwrap();
    let complete = restored.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(complete.phase, AcquisitionPhase::Complete, "{complete:?}");
    assert_eq!(complete.content_id, Some(ContentId::from_bytes(&payload)));
    assert_eq!(registrar.records.lock().unwrap().len(), 1);
    // A third process still dedupes the completed infohash.
    let third = AcquisitionManager::new(config);
    assert!(third.find_by_infohash(&hex::encode(&info_hash)).is_some());
    assert!(matches!(
        third.add_magnet(
            &format!(
                "magnet:?xt=urn:btih:{}&dn=persist.bin",
                hex::encode(&info_hash)
            ),
            AcquisitionOptions::new("/library/elsewhere.bin"),
        ),
        Err(Error::AlreadyExists(_))
    ));
}

#[test]
fn per_job_profile_overrides_manager_default_and_fails_closed() {
    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "per-job-vpn.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let protected = ProtectedTransport {
        interface: "fixturewg0".into(),
        bind_address: Ipv4Addr::LOCALHOST.into(),
        label: "fixture-vpn".into(),
    };
    let fixture = FixtureTunnel::new(protected.clone());
    fixture.lose();
    let root = tempdir();
    let registrar = RecordingRegistrar::default();
    let mut config = ManagerConfig::new(&root);
    config.max_active = 1;
    config.transport = TransportProfile::Direct;
    config.tunnel_probe = Arc::new(fixture);
    config.registrar = Arc::new(registrar.clone());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("/library/per-job-vpn.bin")
                .with_peer(seed.addr)
                .with_transport(TransportProfile::Protected(protected)),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(5)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Failed);
    assert!(status.detail.unwrap().contains("protected transport"));
    assert_eq!(seed.accepts.load(Ordering::SeqCst), 0);
    assert!(registrar.records.lock().unwrap().is_empty());
}

#[cfg(feature = "vfs")]
#[test]
fn vfs_registrar_streams_large_file_with_bounded_ingest() {
    use crate::VfsRegistrar;

    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "stream.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let root = tempdir();
    let vfs_root = root.join("vfs");
    let staging = root.join("staging");
    let mut config = ManagerConfig::new(&staging);
    config.max_active = 1;
    // Threshold below the fixture size forces the staged-publish streaming path.
    config.registrar = Arc::new(VfsRegistrar::open_with_stream_threshold(&vfs_root, 1024).unwrap());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("library/stream.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    let mut vfs = fungos_vfs::Vfs::open(&vfs_root).unwrap();
    assert_eq!(vfs.get("library/stream.bin").unwrap(), payload);
    let entry = vfs.file("library/stream.bin").unwrap().unwrap();
    assert_eq!(entry.content_id.0, status.content_id.unwrap().to_string());
    assert_eq!(entry.hydration, fungos_vfs::Hydration::Present);
}

fn tempdir() -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "fungos-torrent-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&path).unwrap();
    path
}

#[cfg(feature = "vfs")]
#[test]
fn vfs_registrar_writes_a_verified_namespace_entry() {
    use crate::VfsRegistrar;

    let payload = payload();
    let (torrent_bytes, _hash, info_bytes) = torrent(&payload, "vfs.bin");
    let seed = Seed::start(payload.clone(), info_bytes, Duration::ZERO);
    let root = tempdir();
    let vfs_root = root.join("vfs");
    let staging = root.join("staging");
    let mut config = ManagerConfig::new(&staging);
    config.max_active = 1;
    config.registrar = Arc::new(VfsRegistrar::open(&vfs_root).unwrap());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("library/vfs.bin").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    let mut vfs = fungos_vfs::Vfs::open(&vfs_root).unwrap();
    let stored = vfs.get("library/vfs.bin").unwrap();
    assert_eq!(stored, payload);
    assert_eq!(
        vfs.file("library/vfs.bin").unwrap().unwrap().content_id.0,
        status.content_id.unwrap().to_string()
    );
}

#[cfg(feature = "vfs")]
#[test]
fn vfs_registrar_stores_each_multi_file_path() {
    use crate::VfsRegistrar;

    let whole = payload();
    let files = vec![
        ("dir/a.bin", whole[..40_000].to_vec()),
        ("b.bin", whole[40_000..].to_vec()),
    ];
    let (torrent_bytes, _hash, info_bytes, concatenated) = multi_torrent(&files, None);
    let seed = Seed::start(concatenated.clone(), info_bytes, Duration::ZERO);
    let root = tempdir();
    let vfs_root = root.join("vfs");
    let staging = root.join("staging");
    let mut config = ManagerConfig::new(&staging);
    config.max_active = 1;
    config.registrar = Arc::new(VfsRegistrar::open(&vfs_root).unwrap());
    let manager = AcquisitionManager::new(config);
    let id = manager
        .add_torrent(
            &torrent_bytes,
            AcquisitionOptions::new("library/multi").with_peer(seed.addr),
        )
        .unwrap();
    manager.start_pending().unwrap();
    let status = manager.wait(&id, Duration::from_secs(10)).unwrap();
    assert_eq!(status.phase, AcquisitionPhase::Complete, "{status:?}");
    let mut vfs = fungos_vfs::Vfs::open(&vfs_root).unwrap();
    assert_eq!(vfs.get("library/multi/dir/a.bin").unwrap(), files[0].1);
    assert_eq!(vfs.get("library/multi/b.bin").unwrap(), files[1].1);
}

//! Host implementation of `soil:inference`.
//!
//! The host owns endpoint discovery, Geode credentials, scrubbing, model alias
//! resolution and transport. A Spore names a model, messages and an optional
//! stream; it never sees a provider route or credential.

use std::io::{BufReader, Cursor, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::Engine;
use serde_json::{Value, json};
use soil_inference::{GeodeResolver, SoilConfig};
use soil_scrub::Scrubber;
use wasmtime::component::{HasSelf, Linker, ResourceTable};

wasmtime::component::bindgen!({
    path: "wit",
    world: "host",
    with: {
        "soil:inference/inference.completion-stream": CompletionStream,
    },
});

pub mod api {
    pub use crate::soil::inference::inference::*;
}

pub use wasmtime::component::Resource;

const MAX_CHUNK: usize = 16 * 1024;
const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_HEADER_TIMEOUT: Duration = Duration::from_secs(120);
const STREAM_READ_SLICE: Duration = Duration::from_secs(5);
const STREAM_CANCEL_POLL: Duration = Duration::from_millis(25);
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const BASE64_STANDARD: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

enum StreamOutcome {
    Data(Vec<u8>),
    Eof,
    Error,
}

pub struct CompletionStream {
    rx: Option<Receiver<StreamOutcome>>,
    cancelled: Arc<AtomicBool>,
    done: bool,
}

impl CompletionStream {
    fn spawn(reader: Box<dyn Read + Send + Sync>) -> Result<Self, api::Error> {
        let (tx, rx) = mpsc::sync_channel::<StreamOutcome>(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancelled.clone();
        thread::Builder::new()
            .name("soil-inference-stream".into())
            .spawn(move || {
                let mut reader = reader;
                let mut buffer = vec![0u8; MAX_CHUNK];
                loop {
                    if worker_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) => {
                            if !worker_cancel.load(Ordering::Acquire) {
                                let _ = tx.send(StreamOutcome::Eof);
                            }
                            break;
                        }
                        Ok(read) => {
                            if worker_cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let chunk = buffer[..read].to_vec();
                            if tx.send(StreamOutcome::Data(chunk)).is_err() {
                                break;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => {
                            if !worker_cancel.load(Ordering::Acquire) {
                                let _ = tx.send(StreamOutcome::Error);
                            }
                            break;
                        }
                    }
                }
                // reader is dropped here, closing the upstream stream promptly.
                drop(reader);
            })
            .map_err(|_| api::Error::Io)?;
        Ok(Self {
            rx: Some(rx),
            cancelled,
            done: false,
        })
    }

    fn cancel_inner(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.done = true;
        // Dropping the receiver unblocks a worker waiting to send and lets the
        // reader thread exit on its next bounded socket read slice.
        self.rx.take();
    }

    fn next_chunk(&mut self, timeout_ms: u32) -> Result<Option<api::Chunk>, api::Error> {
        if self.cancelled.load(Ordering::Acquire) || self.done || self.rx.is_none() {
            self.done = true;
            self.rx.take();
            return Ok(Some(Self::terminal_chunk()));
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms.max(1)));
        loop {
            if self.cancelled.load(Ordering::Acquire) {
                self.done = true;
                self.rx.take();
                return Ok(Some(Self::terminal_chunk()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait = (deadline - now).min(STREAM_CANCEL_POLL);
            let Some(rx) = self.rx.as_ref() else {
                self.done = true;
                return Ok(Some(Self::terminal_chunk()));
            };
            match rx.recv_timeout(wait) {
                Ok(StreamOutcome::Data(data)) => {
                    return Ok(Some(api::Chunk { data, done: false }));
                }
                Ok(StreamOutcome::Eof) => {
                    self.done = true;
                    self.rx.take();
                    return Ok(Some(Self::terminal_chunk()));
                }
                Ok(StreamOutcome::Error) => {
                    self.done = true;
                    self.rx.take();
                    return Err(api::Error::Io);
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.done = true;
                    self.rx.take();
                    if self.cancelled.load(Ordering::Acquire) {
                        return Ok(Some(Self::terminal_chunk()));
                    }
                    return Err(api::Error::Io);
                }
            }
        }
    }

    fn terminal_chunk() -> api::Chunk {
        api::Chunk {
            data: Vec::new(),
            done: true,
        }
    }

    #[cfg(test)]
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancelled.clone()
    }
}

impl Drop for CompletionStream {
    fn drop(&mut self) {
        self.cancel_inner();
    }
}

enum StreamIo {
    Plain(TcpStream),
    Tls(Box<ureq::rustls::StreamOwned<ureq::rustls::ClientConnection, TcpStream>>),
}

impl StreamIo {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            StreamIo::Plain(stream) => stream.set_read_timeout(timeout),
            StreamIo::Tls(stream) => stream.sock.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            StreamIo::Plain(stream) => stream.set_write_timeout(timeout),
            StreamIo::Tls(stream) => stream.sock.set_write_timeout(timeout),
        }
    }
}

impl Read for StreamIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            StreamIo::Plain(stream) => stream.read(buf),
            StreamIo::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for StreamIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            StreamIo::Plain(stream) => stream.write(buf),
            StreamIo::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            StreamIo::Plain(stream) => stream.flush(),
            StreamIo::Tls(stream) => stream.flush(),
        }
    }
}

struct SyncReader<R>(Mutex<R>);

impl<R: Read> Read for SyncReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("stream reader lock poisoned"))?
            .read(buf)
    }
}

struct PrefixedReader<R> {
    prefix: Cursor<Vec<u8>>,
    inner: R,
}

impl<R: Read> Read for PrefixedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.prefix.read(buf)?;
        if read > 0 {
            Ok(read)
        } else {
            self.inner.read(buf)
        }
    }
}

struct LimitedReader<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let max = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..max])?;
        self.remaining -= read;
        Ok(read)
    }
}

struct ChunkedReader<R: Read> {
    inner: BufReader<R>,
    remaining: usize,
    done: bool,
}

impl<R: Read> ChunkedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner: BufReader::new(inner),
            remaining: 0,
            done: false,
        }
    }

    fn read_line(&mut self) -> std::io::Result<Vec<u8>> {
        let mut line = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            if self.inner.read(&mut byte)? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated chunk header",
                ));
            }
            line.push(byte[0]);
            if line.ends_with(b"\r\n") {
                return Ok(line);
            }
            if line.len() > 8192 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunk header too long",
                ));
            }
        }
    }
}

impl<R: Read> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        if self.remaining == 0 {
            let line = self.read_line()?;
            let text = std::str::from_utf8(&line[..line.len() - 2]).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk header")
            })?;
            let size_text = text.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "bad chunk size")
            })?;
            if size == 0 {
                loop {
                    let trailer = self.read_line()?;
                    if trailer == b"\r\n" {
                        break;
                    }
                }
                self.done = true;
                return Ok(0);
            }
            self.remaining = size;
        }
        let max = buf.len().min(self.remaining);
        let read = self.inner.read(&mut buf[..max])?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated chunk body",
            ));
        }
        self.remaining -= read;
        if self.remaining == 0 {
            let mut crlf = [0u8; 2];
            self.inner.read_exact(&mut crlf)?;
            if crlf != *b"\r\n" {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "bad chunk terminator",
                ));
            }
        }
        Ok(read)
    }
}

enum HttpBody {
    Close(PrefixedReader<StreamIo>),
    Length(LimitedReader<PrefixedReader<StreamIo>>),
    Chunked(ChunkedReader<BufReader<PrefixedReader<StreamIo>>>),
}

impl Read for HttpBody {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            HttpBody::Close(reader) => reader.read(buf),
            HttpBody::Length(reader) => reader.read(buf),
            HttpBody::Chunked(reader) => reader.read(buf),
        }
    }
}

fn stream_status_error(status: u16) -> api::Error {
    match status {
        401 | 403 => api::Error::Auth,
        408 => api::Error::Unavailable,
        429 => api::Error::OverBudget,
        _ => api::Error::Unavailable,
    }
}

fn valid_header_value(value: &str) -> bool {
    !value.contains('\r') && !value.contains('\n')
}

pub struct InferenceHost {
    table: ResourceTable,
    agent: ureq::Agent,
    stream_header_timeout: Duration,
    stream_read_timeout: Duration,
    base_url: String,
    voice_url: Option<String>,
    stt_url: Option<String>,
    stt_model: Option<String>,
    api_key: Option<String>,
    provider: String,
    model: String,
    session_id: Option<String>,
    scrubber: Scrubber,
    /// Optional Bifrost context store: `(base_url, bearer token)`. When set and
    /// a session is known, only the unseen suffix of `messages` is appended and
    /// the transcript is read back. Any failure falls back to the request's own
    /// messages, so the normal full-messages path is always available.
    context_store: Option<(String, Option<String>)>,
}

impl InferenceHost {
    pub fn open(config_path: impl AsRef<std::path::Path>, profile: Option<&str>) -> Result<Self> {
        let config = SoilConfig::load(config_path.as_ref())?;
        Self::from_config(config, profile)
    }

    pub fn from_config(config: SoilConfig, profile: Option<&str>) -> Result<Self> {
        let resolved = config.resolve(profile)?;
        let base_url = resolved
            .base_url
            .clone()
            .context("inference profile has no base URL or service endpoint")?;
        let api_key = match resolved.api_key.clone() {
            Some(key) => Some(key),
            None => resolved
                .credential
                .as_deref()
                .map(|handle| GeodeResolver::new(config.geode.clone()).resolve(handle))
                .transpose()?
                .flatten(),
        };
        if api_key.is_none() && resolved.credential.is_some() {
            anyhow::bail!("Geode credential did not resolve");
        }
        let mut host = Self::new(
            base_url,
            api_key,
            resolved.provider.unwrap_or_else(|| "unknown".into()),
            resolved.model.unwrap_or_else(|| "default".into()),
        );
        if let Some(url) = std::env::var("BIFROST_CONTEXT_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        {
            let token = std::env::var("BIFROST_CONTEXT_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty());
            host = host.with_context_store(url, token);
        }
        Ok(host)
    }

    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            table: ResourceTable::new(),
            agent: ureq::AgentBuilder::new().build(),
            stream_header_timeout: STREAM_HEADER_TIMEOUT,
            stream_read_timeout: STREAM_READ_SLICE,
            base_url: base_url.into(),
            voice_url: None,
            stt_url: None,
            stt_model: None,
            api_key,
            provider: provider.into(),
            model: model.into(),
            session_id: None,
            scrubber: Scrubber::new(),
            context_store: None,
        }
    }

    fn url(&self, path: &str) -> String {
        let base = self.base_url.trim_end_matches('/');
        let path = path.trim_start_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/{}", path.strip_prefix("v1/").unwrap_or(path))
        } else {
            format!("{base}/{path}")
        }
    }

    /// Set the session identifier used by providers that route a conversation
    /// across requests, such as OpenCode Go (`x-opencode-session`).
    pub fn with_session(mut self, session: impl Into<String>) -> Self {
        self.session_id = Some(session.into());
        self
    }

    /// Route transcripts through a Bifrost context store (best-effort).
    ///
    /// The store is optional: a missing URL, network error, non-2xx, or an
    /// unparseable transcript all fall back to the request's own messages.
    pub fn with_context_store(mut self, url: impl Into<String>, token: Option<String>) -> Self {
        let url = url.into().trim().trim_end_matches('/').to_owned();
        self.context_store = if url.is_empty() {
            None
        } else {
            Some((url, token))
        };
        self
    }

    fn context_conversation(session: &str) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(session.as_bytes())
    }

    /// Best-effort delta sync with the Bifrost context store.
    ///
    /// The store is the transcript of record when it is reachable: append only
    /// the suffix not yet stored as JSONL, then read the whole transcript back
    /// and use it. Every failure returns `messages` unchanged.
    fn sync_context(&mut self, messages: Vec<Value>) -> Vec<Value> {
        let Some((base, token)) = self.context_store.clone() else {
            return messages;
        };
        let Some(session) = self.session_id.clone() else {
            return messages;
        };
        let conversation = Self::context_conversation(&session);
        let stored = match self.context_render(&base, token.as_deref(), &conversation) {
            Ok(text) => text.lines().filter(|line| !line.trim().is_empty()).count(),
            Err(_) => return messages,
        };
        if stored > messages.len() {
            return messages;
        }
        if stored < messages.len() {
            let mut delta = Vec::new();
            for message in &messages[stored..] {
                let Ok(mut line) = serde_json::to_vec(message) else {
                    return messages;
                };
                line.push(b'\n');
                delta.extend_from_slice(&line);
            }
            if self
                .context_append(&base, token.as_deref(), &conversation, &delta)
                .is_err()
            {
                return messages;
            }
        }
        let rendered = match self.context_render(&base, token.as_deref(), &conversation) {
            Ok(text) => text,
            Err(_) => return messages,
        };
        let mut restored = Vec::new();
        for line in rendered.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => restored.push(value),
                Err(_) => return messages,
            }
        }
        if restored.is_empty() {
            messages
        } else {
            restored
        }
    }

    fn context_render(
        &self,
        base: &str,
        token: Option<&str>,
        conversation: &str,
    ) -> Result<String> {
        let url = format!("{base}/v1/context/{conversation}/render");
        let mut request = self.agent.get(&url);
        if let Some(token) = token {
            request = request.set("authorization", &format!("Bearer {token}"));
        }
        let response = request.call().map_err(|error| anyhow::anyhow!("{error}"))?;
        let mut text = String::new();
        response
            .into_reader()
            .read_to_string(&mut text)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(text)
    }

    fn context_append(
        &self,
        base: &str,
        token: Option<&str>,
        conversation: &str,
        delta: &[u8],
    ) -> Result<()> {
        let url = format!("{base}/v1/context/{conversation}/append");
        let mut request = self
            .agent
            .post(&url)
            .set("content-type", "application/json");
        if let Some(token) = token {
            request = request.set("authorization", &format!("Bearer {token}"));
        }
        request
            .send_json(json!({
                "delta": BASE64_STANDARD.encode(delta),
                "encoding": "base64",
            }))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(())
    }

    /// Use a dedicated speaker-embedding service. Text inference and voice
    /// inference can have different hosts and model runtimes.
    pub fn with_voice_url(mut self, url: impl Into<String>) -> Self {
        self.voice_url = Some(url.into());
        self
    }

    /// Use a dedicated speech-to-text service. The chat route is never used
    /// for audio, even when both live behind the same gateway.
    pub fn with_stt_url(mut self, url: impl Into<String>) -> Self {
        self.stt_url = Some(url.into());
        self
    }

    pub fn with_stt_model(mut self, model: impl Into<String>) -> Self {
        self.stt_model = Some(model.into());
        self
    }

    fn url_at(base: &str, path: &str) -> String {
        let base = base.trim_end_matches('/');
        let path = path.trim_start_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/{}", path.strip_prefix("v1/").unwrap_or(path))
        } else {
            format!("{base}/{path}")
        }
    }

    fn request_with(&self, agent: &ureq::Agent, method: &str, url: &str) -> ureq::Request {
        let mut request = agent.request(method, url);
        if let Some(key) = &self.api_key {
            request = request.set("authorization", &format!("Bearer {key}"));
        }
        if let Some(session) = &self.session_id {
            request = request.set("x-opencode-session", session);
        }
        request
    }

    fn request(&self, method: &str, url: &str) -> ureq::Request {
        self.request_with(&self.agent, method, url)
    }

    #[cfg(test)]
    fn with_stream_read_timeout(mut self, timeout: Duration) -> Self {
        self.stream_read_timeout = timeout;
        self
    }

    #[cfg(test)]
    fn with_stream_header_timeout(mut self, timeout: Duration) -> Self {
        self.stream_header_timeout = timeout;
        self
    }

    fn open_stream_reader(
        &self,
        url: &str,
        body: &[u8],
    ) -> Result<Box<dyn Read + Send + Sync>, api::Error> {
        let parsed = ureq::Agent::new()
            .request("POST", url)
            .request_url()
            .map_err(|_| api::Error::Unavailable)?;
        let scheme = parsed.scheme().to_string();
        if scheme != "http" && scheme != "https" {
            return Err(api::Error::Unavailable);
        }
        let host = parsed.host().to_string();
        let host_for_connect = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let port = parsed
            .port()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let host_for_header = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        let host_header = if (scheme == "http" && port == 80) || (scheme == "https" && port == 443)
        {
            host_for_header
        } else {
            format!("{host_for_header}:{port}")
        };
        let mut path = parsed.as_url().path().to_string();
        if path.is_empty() {
            path.push('/');
        }
        if let Some(query) = parsed.as_url().query() {
            path.push('?');
            path.push_str(query);
        }
        let addresses: Vec<_> = (host_for_connect.as_str(), port)
            .to_socket_addrs()
            .map_err(|_| api::Error::Unavailable)?
            .collect();
        let connect_deadline = Instant::now() + STREAM_CONNECT_TIMEOUT;
        let mut connected = None;
        for address in addresses {
            let Some(left) = connect_deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
            else {
                break;
            };
            if let Ok(stream) = TcpStream::connect_timeout(&address, left) {
                connected = Some(stream);
                break;
            }
        }
        let tcp = connected.ok_or(api::Error::Unavailable)?;
        tcp.set_nodelay(true).map_err(|_| api::Error::Unavailable)?;
        tcp.set_write_timeout(Some(STREAM_WRITE_TIMEOUT))
            .map_err(|_| api::Error::Unavailable)?;
        let header_deadline =
            Instant::now() + self.stream_header_timeout.max(Duration::from_millis(1));
        let remaining = || {
            header_deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
        };
        let Some(left) = remaining() else {
            return Err(api::Error::Unavailable);
        };
        tcp.set_read_timeout(Some(left))
            .map_err(|_| api::Error::Unavailable)?;
        let mut io = if scheme == "https" {
            let mut roots = ureq::rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let mut config = ureq::rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            let server_name = ureq::rustls::pki_types::ServerName::try_from(host_for_connect)
                .map_err(|_| api::Error::Unavailable)?;
            let connection = ureq::rustls::ClientConnection::new(Arc::new(config), server_name)
                .map_err(|_| api::Error::Unavailable)?;
            StreamIo::Tls(Box::new(ureq::rustls::StreamOwned::new(connection, tcp)))
        } else {
            StreamIo::Plain(tcp)
        };
        let mut head = format!(
            "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: text/event-stream\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(key) = &self.api_key {
            if !valid_header_value(key) {
                return Err(api::Error::Invalid);
            }
            head.push_str(&format!("Authorization: Bearer {key}\r\n"));
        }
        if let Some(session) = &self.session_id {
            if !valid_header_value(session) {
                return Err(api::Error::Invalid);
            }
            head.push_str(&format!("x-opencode-session: {session}\r\n"));
        }
        head.push_str("\r\n");
        io.set_write_timeout(Some(STREAM_WRITE_TIMEOUT))
            .map_err(|_| api::Error::Unavailable)?;
        io.write_all(head.as_bytes())
            .and_then(|_| io.write_all(body))
            .and_then(|_| io.flush())
            .map_err(|_| api::Error::Unavailable)?;
        let mut received = Vec::new();
        let mut temp = [0u8; 4096];
        let header_end;
        loop {
            let Some(left) = remaining() else {
                return Err(api::Error::Unavailable);
            };
            io.set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .map_err(|_| api::Error::Unavailable)?;
            match io.read(&mut temp) {
                Ok(0) => return Err(api::Error::Unavailable),
                Ok(read) => {
                    received.extend_from_slice(&temp[..read]);
                    if let Some(pos) = received.windows(4).position(|window| window == b"\r\n\r\n")
                    {
                        header_end = pos + 4;
                        break;
                    }
                    if received.len() > MAX_HTTP_HEADER_BYTES {
                        return Err(api::Error::Unavailable);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return Err(api::Error::Unavailable),
            }
        }
        let head_text = String::from_utf8_lossy(&received[..header_end - 4]);
        let mut lines = head_text.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|value| value.parse::<u16>().ok())
            .ok_or(api::Error::Unavailable)?;
        let headers: Vec<(String, String)> = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();
        if !(200..300).contains(&status) {
            return Err(stream_status_error(status));
        }
        let chunked = headers.iter().any(|(name, value)| {
            name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
        });
        let content_length = headers.iter().find_map(|(name, value)| {
            if name == "content-length" {
                value.parse::<usize>().ok()
            } else {
                None
            }
        });
        io.set_read_timeout(Some(self.stream_read_timeout.max(Duration::from_millis(1))))
            .map_err(|_| api::Error::Unavailable)?;
        let prefixed = PrefixedReader {
            prefix: Cursor::new(received[header_end..].to_vec()),
            inner: io,
        };
        let body = if chunked {
            HttpBody::Chunked(ChunkedReader::new(BufReader::new(prefixed)))
        } else if let Some(remaining) = content_length {
            HttpBody::Length(LimitedReader {
                inner: prefixed,
                remaining,
            })
        } else {
            HttpBody::Close(prefixed)
        };
        Ok(Box::new(SyncReader(Mutex::new(body))))
    }

    fn body(&mut self, request: &api::Request, stream: bool) -> Result<Value, api::Error> {
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|message| {
                let scrubbed = message
                    .content
                    .as_deref()
                    .map(|content| self.scrubber.scrub(content));
                let mut value = json!({
                    "role": role_name(message.role),
                    "content": scrubbed.clone().map(Value::String).unwrap_or(Value::Null),
                });
                if !message.attachments.is_empty() {
                    let mut parts = Vec::new();
                    if let Some(text) = scrubbed.filter(|text| !text.is_empty()) {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    for attachment in &message.attachments {
                        if !attachment.mime_type.starts_with("image/") {
                            return Err(api::Error::Invalid);
                        }
                        if let Some(text) = &attachment.extracted_text {
                            parts.push(json!({
                                "type": "text",
                                "text": format!("[{}]\n{}", attachment.name, self.scrubber.scrub(text)),
                            }));
                        }
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": {
                                "url": format!(
                                    "data:{};base64,{}",
                                    attachment.mime_type,
                                    BASE64_STANDARD.encode(&attachment.data),
                                ),
                            },
                        }));
                    }
                    value["content"] = Value::Array(parts);
                }
                if let Some(name) = &message.name {
                    value["name"] = json!(name);
                }
                if let Some(call_id) = &message.tool_call_id {
                    value["tool_call_id"] = json!(call_id);
                }
                if !message.tool_calls.is_empty() {
                    value["tool_calls"] = json!(
                        message
                            .tool_calls
                            .iter()
                            .map(|call| json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": self.scrubber.scrub(&call.arguments),
                                },
                            }))
                            .collect::<Vec<_>>()
                    );
                }
                Ok(value)
            })
            .collect::<Result<_, api::Error>>()?;
        let messages = self.sync_context(messages);
        let mut body = json!({
            "model": request.model,
            "messages": messages,
            "stream": stream,
        });
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    let parameters: Value =
                        serde_json::from_str(&tool.parameters).map_err(|_| api::Error::Invalid)?;
                    Ok(json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": self.scrubber.scrub(&tool.description),
                            "parameters": parameters,
                        },
                    }))
                })
                .collect::<Result<_, api::Error>>()?;
            body["tools"] = Value::Array(tools);
            body["tool_choice"] = json!("auto");
        }
        if let Some(max) = request.max_output_tokens {
            body["max_tokens"] = json!(max);
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(hint) = &request.prompt_cache_key {
            body["prompt_cache_key"] = json!(hint);
        }
        if stream {
            body["stream_options"] = json!({"include_usage": true});
        }
        Ok(body)
    }

    fn error(error: ureq::Error) -> api::Error {
        match error {
            ureq::Error::Status(401 | 403, _) => api::Error::Auth,
            ureq::Error::Status(408, _) => api::Error::Unavailable,
            ureq::Error::Status(429, _) => api::Error::OverBudget,
            ureq::Error::Status(_, _) | ureq::Error::Transport(_) => api::Error::Unavailable,
        }
    }
}

impl InferenceHost {
    fn voice_embed(
        &mut self,
        request: api::VoiceEmbeddingRequest,
    ) -> Result<api::VoiceEmbeddingResponse, api::Error> {
        if request.pcm16.is_empty()
            || request.pcm16.len() > 2 * 1024 * 1024
            || !(8_000..=192_000).contains(&request.sample_rate)
        {
            return Err(api::Error::Invalid);
        }
        let model = request.model.clone();
        let boundary = format!(
            "soil-voice-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut body = Vec::with_capacity(request.pcm16.len() + 1024);
        let mut field = |name: &str, value: &str| {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        };
        field("model", &request.model);
        field("checkpoint", &request.checkpoint);
        field("sample_rate", &request.sample_rate.to_string());
        if let Some(dimensions) = request.dimensions {
            field("dimensions", &dimensions.to_string());
        }
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"utterance.pcm\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
        body.extend_from_slice(&request.pcm16);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let voice_base = self.voice_url.as_deref().unwrap_or(&self.base_url);
        let response = self
            .request("POST", &Self::url_at(voice_base, "/v1/audio/embeddings"))
            .set(
                "content-type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body)
            .map_err(Self::error)?;
        let value: Value = response.into_json().map_err(|_| api::Error::Io)?;
        let embedding = value
            .get("embedding")
            .and_then(Value::as_array)
            .ok_or(api::Error::Io)?
            .iter()
            .map(|value| value.as_f64().map(|value| value as f32))
            .collect::<Option<Vec<f32>>>()
            .ok_or(api::Error::Io)?;
        if embedding.is_empty()
            || request
                .dimensions
                .is_some_and(|dimensions| embedding.len() != dimensions as usize)
        {
            return Err(api::Error::Invalid);
        }
        let usage = value.get("usage").and_then(|usage| {
            Some(api::EmbedUsage {
                prompt_tokens: u32::try_from(usage.get("prompt_tokens")?.as_u64()?).ok()?,
                total_tokens: u32::try_from(usage.get("total_tokens")?.as_u64()?).ok()?,
            })
        });
        Ok(api::VoiceEmbeddingResponse {
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&model)
                .to_string(),
            embedding,
            usage,
        })
    }
}

impl InferenceHost {
    fn transcribe(
        &mut self,
        request: api::TranscribeRequest,
    ) -> Result<api::TranscribeResponse, api::Error> {
        if request.pcm16.is_empty()
            || request.pcm16.len() > 64 * 1024 * 1024
            || !request.pcm16.len().is_multiple_of(2)
            || !(8_000..=192_000).contains(&request.sample_rate)
        {
            return Err(api::Error::Invalid);
        }
        let model = if request.model.trim().is_empty() {
            self.stt_model.clone().unwrap_or_else(|| self.model.clone())
        } else {
            request.model.clone()
        };
        let wav = soil_codec::wav_mono(&request.pcm16, request.sample_rate)
            .map_err(|_| api::Error::Invalid)?;
        let boundary = format!(
            "soil-stt-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut body = Vec::with_capacity(wav.len() + 1024);
        let mut field = |name: &str, value: &str| {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        };
        field("model", &model);
        field("response_format", "verbose_json");
        if request.timestamps {
            field("timestamp_granularities[]", "word");
            field("timestamp_granularities[]", "segment");
        }
        if request.diarize {
            field("diarize", "true");
        }
        if let Some(language) = &request.language {
            field("language", language);
        }
        if let Some(prompt) = &request.prompt {
            field("prompt", prompt);
        }
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
        body.extend_from_slice(&wav);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

        let stt_base = self.stt_url.as_deref().unwrap_or(&self.base_url);
        let response = self
            .request("POST", &Self::url_at(stt_base, "/v1/audio/transcriptions"))
            .set(
                "content-type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body)
            .map_err(Self::error)?;
        let value: Value = response.into_json().map_err(|_| api::Error::Io)?;
        let text = value
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let duration_ms = value
            .get("duration")
            .and_then(Value::as_f64)
            .map(|seconds| (seconds * 1000.0).max(0.0) as u32);
        let segments: Vec<api::Segment> = value
            .get("segments")
            .and_then(Value::as_array)
            .map(|segments| {
                segments
                    .iter()
                    .filter_map(|segment| {
                        let text = segment.get("text")?.as_str()?.trim().to_string();
                        if text.is_empty() {
                            return None;
                        }
                        let start_ms = segment
                            .get("start")
                            .and_then(Value::as_f64)
                            .map(|value| (value * 1000.0).max(0.0) as u32)
                            .unwrap_or(0);
                        let end_ms = segment
                            .get("end")
                            .and_then(Value::as_f64)
                            .map(|value| (value * 1000.0).max(0.0) as u32)
                            .unwrap_or(start_ms);
                        let speaker = segment.get("speaker").and_then(|speaker| {
                            speaker
                                .as_str()
                                .map(str::to_string)
                                .or_else(|| speaker.as_u64().map(|id| format!("SPEAKER_{id:02}")))
                        });
                        let words = segment
                            .get("words")
                            .and_then(Value::as_array)
                            .map(|words| {
                                words
                                    .iter()
                                    .filter_map(|word| {
                                        let text = word.get("word")?.as_str()?.to_string();
                                        if text.is_empty() {
                                            return None;
                                        }
                                        let start = word
                                            .get("start")
                                            .and_then(Value::as_f64)
                                            .map(|value| (value * 1000.0).max(0.0) as u32)
                                            .unwrap_or(start_ms);
                                        let end = word
                                            .get("end")
                                            .and_then(Value::as_f64)
                                            .map(|value| (value * 1000.0).max(0.0) as u32)
                                            .unwrap_or(end_ms);
                                        Some(api::Word {
                                            text,
                                            start_ms: start,
                                            end_ms: end,
                                            speaker: word
                                                .get("speaker")
                                                .and_then(Value::as_str)
                                                .map(str::to_string),
                                            confidence: word
                                                .get("probability")
                                                .and_then(Value::as_f64)
                                                .map(|value| value as f32),
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some(api::Segment {
                            text,
                            start_ms,
                            end_ms,
                            speaker,
                            words,
                            confidence: segment
                                .get("avg_logprob")
                                .and_then(Value::as_f64)
                                .map(|value| value as f32),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let segments = if segments.is_empty() && !text.is_empty() {
            vec![api::Segment {
                text: text.clone(),
                start_ms: 0,
                end_ms: duration_ms.unwrap_or(0),
                speaker: None,
                words: Vec::new(),
                confidence: None,
            }]
        } else {
            segments
        };
        Ok(api::TranscribeResponse {
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&model)
                .to_string(),
            text,
            language: value
                .get("language")
                .and_then(Value::as_str)
                .map(str::to_string),
            duration_ms,
            segments,
        })
    }
}

impl api::Host for InferenceHost {
    fn models(&mut self) -> Result<Vec<api::Model>, api::Error> {
        let response = self
            .request("GET", &self.url("/v1/models"))
            .call()
            .map_err(Self::error)?;
        let value: Value = response.into_json().map_err(|_| api::Error::Io)?;
        let models = value
            .get("data")
            .and_then(Value::as_array)
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| {
                        let id = model.get("id")?.as_str()?.to_string();
                        let context = model
                            .get("context_window")
                            .or_else(|| model.get("context_length"))
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok());
                        let tier = model
                            .get("tier")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| id.strip_prefix("tier/").map(str::to_string));
                        let capabilities = capabilities(model, &id, tier.as_deref());
                        let embedding_dimensions = model
                            .get("embedding_dimensions")
                            .or_else(|| model.get("embedding-dimensions"))
                            .or_else(|| model.get("dimensions"))
                            .and_then(Value::as_u64)
                            .and_then(|value| u32::try_from(value).ok());
                        Some(api::Model {
                            id,
                            provider: self.provider.clone(),
                            context_window: context,
                            tier,
                            capabilities,
                            embedding_dimensions,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(models)
    }

    fn complete(&mut self, request: api::Request) -> Result<api::Response, api::Error> {
        let body = self.body(&request, false)?;
        let response = self
            .request("POST", &self.url("/v1/chat/completions"))
            .set("content-type", "application/json")
            .send_json(body)
            .map_err(Self::error)?;
        let value: Value = response.into_json().map_err(|_| api::Error::Io)?;
        let choice = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
            .ok_or(api::Error::Io)?;
        let message = choice.get("message").ok_or(api::Error::Io)?;
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .map(str::to_string);
        let reasoning = message
            .get("reasoning_content")
            .or_else(|| message.get("reasoning"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(|calls| {
                calls
                    .iter()
                    .enumerate()
                    .filter_map(|(index, call)| {
                        let function = call.get("function")?;
                        Some(api::ToolCall {
                            id: call
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("call_{index}")),
                            name: function.get("name")?.as_str()?.to_string(),
                            arguments: function
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let finish_reason = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string);
        let usage = value.get("usage").and_then(|usage| {
            Some(api::Usage {
                prompt_tokens: u32::try_from(usage.get("prompt_tokens")?.as_u64()?).ok()?,
                completion_tokens: u32::try_from(usage.get("completion_tokens")?.as_u64()?).ok()?,
                total_tokens: u32::try_from(usage.get("total_tokens")?.as_u64()?).ok()?,
            })
        });
        Ok(api::Response {
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&self.model)
                .to_string(),
            message: api::Message {
                role: api::Role::Assistant,
                content,
                name: None,
                tool_call_id: None,
                tool_calls,
                attachments: Vec::new(),
                reasoning,
            },
            finish_reason,
            usage,
        })
    }

    fn embed(&mut self, request: api::EmbedRequest) -> Result<api::EmbedResponse, api::Error> {
        let model = request.model.clone();
        let expected = request.inputs.len();
        let inputs: Vec<String> = request
            .inputs
            .iter()
            .map(|input| self.scrubber.scrub(input))
            .collect();
        let mut body = json!({"model": model, "input": inputs});
        if let Some(dimensions) = request.dimensions {
            body["dimensions"] = json!(dimensions);
        }
        if let Some(hint) = &request.prompt_cache_key {
            body["prompt_cache_key"] = json!(hint);
        }
        let response = self
            .request("POST", &self.url("/v1/embeddings"))
            .set("content-type", "application/json")
            .send_json(body)
            .map_err(Self::error)?;
        let value: Value = response.into_json().map_err(|_| api::Error::Io)?;
        let mut rows: Vec<(usize, Vec<f32>)> = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or(api::Error::Io)?
            .iter()
            .enumerate()
            .filter_map(|(position, row)| {
                let index = row
                    .get("index")
                    .and_then(Value::as_u64)
                    .map(|index| index as usize)
                    .unwrap_or(position);
                let vector = row
                    .get("embedding")?
                    .as_array()?
                    .iter()
                    .map(|value| value.as_f64().map(|value| value as f32))
                    .collect::<Option<Vec<f32>>>()?;
                Some((index, vector))
            })
            .collect();
        rows.sort_by_key(|(index, _)| *index);
        let vectors: Vec<Vec<f32>> = rows.into_iter().map(|(_, vector)| vector).collect();
        if vectors.len() != expected {
            return Err(api::Error::Invalid);
        }
        let usage = value.get("usage").and_then(|usage| {
            Some(api::EmbedUsage {
                prompt_tokens: u32::try_from(usage.get("prompt_tokens")?.as_u64()?).ok()?,
                total_tokens: u32::try_from(usage.get("total_tokens")?.as_u64()?).ok()?,
            })
        });
        Ok(api::EmbedResponse {
            model: value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&model)
                .to_string(),
            vectors,
            usage,
        })
    }

    fn voice_embed(
        &mut self,
        request: api::VoiceEmbeddingRequest,
    ) -> Result<api::VoiceEmbeddingResponse, api::Error> {
        InferenceHost::voice_embed(self, request)
    }

    fn transcribe(
        &mut self,
        request: api::TranscribeRequest,
    ) -> Result<api::TranscribeResponse, api::Error> {
        InferenceHost::transcribe(self, request)
    }

    fn open_stream(
        &mut self,
        request: api::Request,
    ) -> Result<Resource<CompletionStream>, api::Error> {
        let body = self.body(&request, true)?;
        let body = serde_json::to_vec(&body).map_err(|_| api::Error::Invalid)?;
        // Header/connect/write policy is separate from the bounded body read
        // slice: a slow upstream may use the header timeout, while cancel/drop
        // still cleans up a blocked body reader within the read slice.
        let reader = self.open_stream_reader(&self.url("/v1/chat/completions"), &body)?;
        let stream = CompletionStream::spawn(reader)?;
        self.table.push(stream).map_err(|_| api::Error::OverBudget)
    }

    fn state(&mut self) -> Result<api::InferenceState, api::Error> {
        Ok(api::InferenceState {
            ready: true,
            provider: self.provider.clone(),
            model: self.model.clone(),
        })
    }
}

impl api::HostCompletionStream for InferenceHost {
    fn next(
        &mut self,
        stream: Resource<CompletionStream>,
        timeout_ms: u32,
    ) -> Result<Option<api::Chunk>, api::Error> {
        let stream = self
            .table
            .get_mut(&stream)
            .map_err(|_| api::Error::Invalid)?;
        stream.next_chunk(timeout_ms)
    }

    fn cancel(&mut self, stream: Resource<CompletionStream>) -> Result<(), api::Error> {
        let stream = self
            .table
            .get_mut(&stream)
            .map_err(|_| api::Error::Invalid)?;
        stream.cancel_inner();
        Ok(())
    }

    fn drop(&mut self, stream: Resource<CompletionStream>) -> Result<(), wasmtime::Error> {
        if let Ok(mut stream) = self.table.delete(stream) {
            stream.cancel_inner();
        }
        Ok(())
    }
}

fn role_name(role: api::Role) -> &'static str {
    match role {
        api::Role::System => "system",
        api::Role::User => "user",
        api::Role::Assistant => "assistant",
        api::Role::Tool => "tool",
    }
}

fn capabilities(model: &Value, id: &str, tier: Option<&str>) -> Vec<api::Capability> {
    let mut capabilities: Vec<api::Capability> = model
        .get("capabilities")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|value| match value {
                    "chat" => Some(api::Capability::Chat),
                    "tools" => Some(api::Capability::Tools),
                    "vision" => Some(api::Capability::Vision),
                    "embeddings" => Some(api::Capability::Embeddings),
                    "rerank" => Some(api::Capability::Rerank),
                    "transcription" | "stt" | "audio-transcription" => {
                        Some(api::Capability::Transcription)
                    }
                    "speech" | "tts" | "audio-speech" => Some(api::Capability::Speech),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    if capabilities.is_empty() {
        if id.contains("embed") || tier == Some("embed") {
            capabilities.push(api::Capability::Embeddings);
        } else {
            capabilities.push(api::Capability::Chat);
        }
    }
    capabilities
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> anyhow::Result<()>
where
    T: api::Host + 'static,
{
    api::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::{Shutdown, TcpListener, TcpStream};
    use std::sync::{Condvar, Mutex};
    use std::thread;

    fn fixture_request() -> api::Request {
        api::Request {
            model: "fixture-field".into(),
            messages: Vec::new(),
            tools: Vec::new(),
            max_output_tokens: None,
            temperature: None,
            prompt_cache_key: None,
        }
    }

    fn read_fixture_request(stream: &mut TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        let header_end;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => return,
                Ok(read) => {
                    buf.extend_from_slice(&chunk[..read]);
                    if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }
                Err(_) => return,
            }
        }
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut have = buf.len().saturating_sub(header_end);
        while have < content_length {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => have += read,
                Err(_) => break,
            }
        }
    }

    fn fixture_server<F>(script: F) -> (String, thread::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_fixture_request(&mut stream);
            script(stream);
        });
        (format!("http://{address}"), worker)
    }

    fn write_sse_headers(stream: &mut TcpStream) {
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        stream.flush().unwrap();
    }

    fn fixture_stream_host(url: String) -> InferenceHost {
        InferenceHost::new(url, None, "fixture", "fixture-field")
            .with_stream_read_timeout(Duration::from_millis(20))
    }

    fn wait_for_close(stream: &mut TcpStream) -> bool {
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut byte = [0u8; 1];
        for _ in 0..8 {
            match stream.read(&mut byte) {
                Ok(0) => return true,
                Ok(_) => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    continue;
                }
                Err(_) => return true,
            }
        }
        false
    }

    #[test]
    fn next_times_out_before_content_and_cancel_cleans_up() {
        let (url, worker) = fixture_server(|mut stream| {
            write_sse_headers(&mut stream);
            assert!(
                wait_for_close(&mut stream),
                "cancelled stream did not close upstream fixture socket"
            );
        });
        let mut host = fixture_stream_host(url);
        let stream = api::Host::open_stream(&mut host, fixture_request()).unwrap();
        let rep = stream.rep();
        let started = Instant::now();
        let outcome = api::HostCompletionStream::next(&mut host, stream, 90).unwrap();
        let elapsed = started.elapsed();
        assert!(outcome.is_none(), "empty stalled stream must time out");
        assert!(
            elapsed >= Duration::from_millis(65),
            "returned too early: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "timeout blocked too long: {elapsed:?}"
        );
        api::HostCompletionStream::cancel(&mut host, Resource::new_own(rep)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn next_times_out_after_content_and_resumes_without_loss() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (url, worker) = fixture_server(move |mut stream| {
            write_sse_headers(&mut stream);
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n")
                .unwrap();
            stream.flush().unwrap();
            let _ = release_rx.recv();
            stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"second\"}}]}\n\n")
                .unwrap();
            stream.flush().unwrap();
            let _ = stream.shutdown(Shutdown::Both);
        });
        let mut host = fixture_stream_host(url);
        let stream = api::Host::open_stream(&mut host, fixture_request()).unwrap();
        let rep = stream.rep();
        let first = api::HostCompletionStream::next(&mut host, stream, 1000)
            .unwrap()
            .unwrap();
        assert!(!first.done);
        assert!(String::from_utf8_lossy(&first.data).contains("first"));

        let stream = Resource::new_own(rep);
        let started = Instant::now();
        let stalled = api::HostCompletionStream::next(&mut host, stream, 90).unwrap();
        let elapsed = started.elapsed();
        assert!(
            stalled.is_none(),
            "partial stream must report timeout, not block"
        );
        assert!(elapsed >= Duration::from_millis(65));
        assert!(elapsed < Duration::from_millis(1500));

        release_tx.send(()).unwrap();
        let stream = Resource::new_own(rep);
        let second = api::HostCompletionStream::next(&mut host, stream, 1000)
            .unwrap()
            .unwrap();
        assert!(!second.done);
        assert!(String::from_utf8_lossy(&second.data).contains("second"));
        worker.join().unwrap();
    }

    #[test]
    fn cancel_during_blocked_read_is_bounded_and_closes_reader() {
        let (url, worker) = fixture_server(|mut stream| {
            write_sse_headers(&mut stream);
            assert!(
                wait_for_close(&mut stream),
                "cancelled blocked read did not close upstream fixture socket"
            );
        });
        let mut host = fixture_stream_host(url);
        let stream = api::Host::open_stream(&mut host, fixture_request()).unwrap();
        let flag = host.table.get_mut(&stream).unwrap().cancel_flag();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = api::HostCompletionStream::next(&mut host, stream, 5000);
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        let chunk = result
            .expect("cancel must produce terminal chunk, not error")
            .expect("chunk");
        assert!(chunk.done);
        assert!(chunk.data.is_empty());
        assert!(
            elapsed < Duration::from_millis(1000),
            "cancel blocked: {elapsed:?}"
        );
        worker.join().unwrap();
    }

    struct GateReader {
        gate: Arc<(Mutex<bool>, Condvar)>,
        dropped: Arc<AtomicBool>,
    }

    impl Read for GateReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            let (lock, wake) = &*self.gate;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = wake.wait(open).unwrap();
            }
            Ok(0)
        }
    }

    impl Drop for GateReader {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    #[test]
    fn completion_stream_deadline_and_drop_cleanup_fixture() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let dropped = Arc::new(AtomicBool::new(false));
        let reader = GateReader {
            gate: gate.clone(),
            dropped: dropped.clone(),
        };
        let mut stream = CompletionStream::spawn(Box::new(reader)).unwrap();
        let flag = stream.cancel_flag();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            flag.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = stream.next_chunk(5000);
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        let chunk = result
            .expect("cancel must produce terminal chunk")
            .expect("chunk");
        assert!(chunk.done);
        assert!(chunk.data.is_empty());
        assert!(elapsed < Duration::from_millis(1000));
        stream.cancel_inner();
        let (lock, wake) = &*gate;
        {
            let mut open = lock.lock().unwrap();
            *open = true;
            wake.notify_all();
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while !dropped.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            dropped.load(Ordering::Acquire),
            "blocked reader was not dropped during cleanup"
        );
    }

    #[test]
    fn cancel_is_idempotent_until_drop_with_terminal_next() {
        let (url, worker) = fixture_server(|mut stream| {
            write_sse_headers(&mut stream);
            assert!(wait_for_close(&mut stream));
        });
        let mut host = fixture_stream_host(url);
        let stream = api::Host::open_stream(&mut host, fixture_request()).unwrap();
        let rep = stream.rep();
        let timed = api::HostCompletionStream::next(&mut host, stream, 60);
        assert!(
            timed.unwrap().is_none(),
            "empty stalled stream must time out"
        );

        assert!(api::HostCompletionStream::cancel(&mut host, Resource::new_own(rep)).is_ok());
        assert!(
            api::HostCompletionStream::cancel(&mut host, Resource::new_own(rep)).is_ok(),
            "cancel must be idempotent"
        );
        for _ in 0..2 {
            let next = api::HostCompletionStream::next(&mut host, Resource::new_own(rep), 20)
                .expect("next after cancel must be terminal, not invalid")
                .expect("terminal chunk");
            assert!(next.done);
            assert!(next.data.is_empty());
        }
        assert!(api::HostCompletionStream::drop(&mut host, Resource::new_own(rep)).is_ok());
        worker.join().unwrap();
    }

    #[test]
    fn header_timeout_is_separate_from_read_slice() {
        let (url, worker) = fixture_server(|mut stream| {
            thread::sleep(Duration::from_millis(120));
            write_sse_headers(&mut stream);
            let _ = stream
                .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"slow-header\"}}]}\n\n");
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
        });
        let mut host =
            fixture_stream_host(url).with_stream_header_timeout(Duration::from_millis(500));
        let started = Instant::now();
        let stream = api::Host::open_stream(&mut host, fixture_request())
            .expect("header wait policy must exceed body read slice");
        assert!(started.elapsed() >= Duration::from_millis(100));
        let chunk = api::HostCompletionStream::next(&mut host, stream, 1000)
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&chunk.data).contains("slow-header"));
        worker.join().unwrap();
    }

    #[test]
    fn header_timeout_is_bounded() {
        let (url, worker) = fixture_server(|mut stream| {
            thread::sleep(Duration::from_millis(120));
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();
        });
        let mut host =
            fixture_stream_host(url).with_stream_header_timeout(Duration::from_millis(40));
        let started = Instant::now();
        let result = api::Host::open_stream(&mut host, fixture_request());
        assert!(matches!(result, Err(api::Error::Unavailable)));
        assert!(started.elapsed() >= Duration::from_millis(25));
        assert!(started.elapsed() < Duration::from_millis(500));
        worker.join().unwrap();
    }

    #[test]
    fn context_store_appends_only_the_suffix_and_falls_back() {
        use std::sync::{Arc, Mutex};

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stored = lines.clone();
        let worker = thread::spawn(move || {
            for _ in 0..6 {
                let mut request = server.recv().unwrap();
                if request.method() == &tiny_http::Method::Post {
                    let mut body = String::new();
                    request.as_reader().read_to_string(&mut body).unwrap();
                    let value: Value = serde_json::from_str(&body).unwrap();
                    let delta = BASE64_STANDARD
                        .decode(value["delta"].as_str().unwrap())
                        .unwrap();
                    let mut lines = stored.lock().unwrap();
                    for line in String::from_utf8(delta).unwrap().lines() {
                        lines.push(line.to_string());
                    }
                    request
                        .respond(tiny_http::Response::from_string(r#"{"ok":true}"#))
                        .unwrap();
                } else {
                    let text = stored.lock().unwrap().join("\n");
                    request
                        .respond(tiny_http::Response::from_string(text))
                        .unwrap();
                }
            }
        });

        let mut host = InferenceHost::new(format!("http://{address}"), None, "soil", "default")
            .with_session("session-1")
            .with_context_store(format!("http://{address}"), None);

        let first = vec![
            json!({"role":"user","content":"one"}),
            json!({"role":"assistant","content":"two"}),
        ];
        assert_eq!(host.sync_context(first.clone()), first);
        let second = vec![
            json!({"role":"user","content":"one"}),
            json!({"role":"assistant","content":"two"}),
            json!({"role":"user","content":"three"}),
            json!({"role":"assistant","content":"four"}),
        ];
        assert_eq!(host.sync_context(second.clone()), second);
        worker.join().unwrap();
        assert_eq!(lines.lock().unwrap().len(), 4);

        // Fallback: a failing store leaves the request's own messages intact.
        let bad = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let bad_address = bad.server_addr().to_ip().unwrap();
        let bad_worker = thread::spawn(move || {
            let request = bad.recv().unwrap();
            request
                .respond(tiny_http::Response::from_string("boom").with_status_code(500))
                .unwrap();
        });
        let mut fallback =
            InferenceHost::new(format!("http://{bad_address}"), None, "soil", "default")
                .with_session("session-2")
                .with_context_store(format!("http://{bad_address}"), None);
        let messages = vec![json!({"role":"user","content":"keep me"})];
        assert_eq!(fallback.sync_context(messages.clone()), messages);
        bad_worker.join().unwrap();
    }

    #[test]
    fn voice_embed_sends_multipart_pcm_to_the_audio_route() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let mut request = server.recv().unwrap();
            assert!(request.url().ends_with("/audio/embeddings"));
            let mut body = Vec::new();
            request.as_reader().read_to_end(&mut body).unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("name=\"model\""));
            assert!(body.contains("fpl/spkrec-ecapa-voxceleb"));
            assert!(body.contains("name=\"checkpoint\""));
            assert!(body.contains("name=\"file\"; filename=\"utterance.pcm\""));
            request
                .respond(
                    tiny_http::Response::from_string(
                        r#"{"model":"fpl/spkrec-ecapa-voxceleb","embedding":[0.1,0.2],"usage":{"prompt_tokens":4,"total_tokens":4}}"#,
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("content-type", "application/json").unwrap(),
                    ),
                )
                .unwrap();
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "soil", "default");
        let response = api::Host::voice_embed(
            &mut host,
            api::VoiceEmbeddingRequest {
                model: "fpl/spkrec-ecapa-voxceleb".into(),
                checkpoint: "sha256:test".into(),
                sample_rate: 16_000,
                dimensions: Some(2),
                pcm16: vec![0, 0, 1, 0],
            },
        )
        .unwrap();
        assert_eq!(response.embedding, vec![0.1, 0.2]);
        assert_eq!(response.usage.unwrap().total_tokens, 4);
        worker.join().unwrap();
    }

    #[test]
    fn transcribe_sends_wav_to_the_stt_route() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let mut request = server.recv().unwrap();
            assert!(request.url().ends_with("/audio/transcriptions"));
            let mut body = Vec::new();
            request.as_reader().read_to_end(&mut body).unwrap();
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("name=\"model\""));
            assert!(body.contains("scribe/stt"));
            assert!(body.contains("name=\"file\"; filename=\"audio.wav\""));
            assert!(body.contains("RIFF"));
            request
                .respond(
                    tiny_http::Response::from_string(
                        r#"{"model":"scribe/stt","text":"hello world","language":"en","duration":1.5,"segments":[{"text":"hello world","start":0.0,"end":1.5,"speaker":0,"words":[{"word":"hello","start":0.0,"end":0.6,"probability":0.9}]}]}"#,
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("content-type", "application/json").unwrap(),
                    ),
                )
                .unwrap();
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "soil", "default")
            .with_stt_url(format!("http://{address}"))
            .with_stt_model("scribe/stt");
        let response = api::Host::transcribe(
            &mut host,
            api::TranscribeRequest {
                model: "scribe/stt".into(),
                sample_rate: 16_000,
                pcm16: vec![0, 0, 1, 0],
                language: Some("en".into()),
                prompt: None,
                timestamps: true,
                diarize: true,
            },
        )
        .unwrap();
        assert_eq!(response.text, "hello world");
        assert_eq!(response.segments[0].speaker.as_deref(), Some("SPEAKER_00"));
        assert_eq!(response.segments[0].words[0].text, "hello");
        assert_eq!(response.duration_ms, Some(1500));
        worker.join().unwrap();
    }

    #[test]
    fn lists_models_and_completes_through_an_upstream() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            for _ in 0..2 {
                let request = server.recv().unwrap();
                if request.url().ends_with("/models") {
                    request
                        .respond(
                            tiny_http::Response::from_string(
                                r#"{"data":[{"id":"laya","context_window":4096}]}"#,
                            )
                            .with_header(
                                tiny_http::Header::from_bytes("content-type", "application/json")
                                    .unwrap(),
                            ),
                        )
                        .unwrap();
                } else {
                    request
                        .respond(
                            tiny_http::Response::from_string(
                                r#"{"model":"laya","choices":[{"message":{"content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#,
                            )
                            .with_header(
                                tiny_http::Header::from_bytes(
                                    "content-type",
                                    "application/json",
                                )
                                .unwrap(),
                            ),
                        )
                        .unwrap();
                }
            }
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "umie", "laya");
        let models = api::Host::models(&mut host).unwrap();
        assert_eq!(models[0].id, "laya");
        let response = api::Host::complete(
            &mut host,
            api::Request {
                model: "laya".into(),
                messages: vec![api::Message {
                    role: api::Role::User,
                    content: Some("hi".into()),
                    name: None,
                    tool_call_id: None,
                    tool_calls: Vec::new(),
                    attachments: Vec::new(),
                    reasoning: None,
                }],
                tools: Vec::new(),
                max_output_tokens: None,
                temperature: None,
                prompt_cache_key: None,
            },
        )
        .unwrap();
        assert_eq!(response.message.content.as_deref(), Some("hello"));
        worker.join().unwrap();
    }

    #[test]
    fn maps_tools_and_tool_calls_through_the_host_contract() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let mut request = server.recv().unwrap();
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["tools"][0]["function"]["name"], "read_file");
            assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
            assert_eq!(body["messages"][1]["role"], "tool");
            assert_eq!(body["messages"][1]["tool_call_id"], "call_1");
            request
                .respond(
                    tiny_http::Response::from_string(
                        r#"{"model":"laya","choices":[{"message":{"content":null,"tool_calls":[{"id":"call_2","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"notes.md\"}"}}]},"finish_reason":"tool_calls"}]}"#,
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("content-type", "application/json").unwrap(),
                    ),
                )
                .unwrap();
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "umie", "laya");
        let response = api::Host::complete(
            &mut host,
            api::Request {
                model: "laya".into(),
                messages: vec![
                    api::Message {
                        role: api::Role::User,
                        content: Some("read notes".into()),
                        name: None,
                        tool_call_id: None,
                        tool_calls: Vec::new(),
                        attachments: Vec::new(),
                        reasoning: None,
                    },
                    api::Message {
                        role: api::Role::Tool,
                        content: Some("contents".into()),
                        name: None,
                        tool_call_id: Some("call_1".into()),
                        tool_calls: Vec::new(),
                        attachments: Vec::new(),
                        reasoning: None,
                    },
                ],
                tools: vec![api::Tool {
                    name: "read_file".into(),
                    description: "read a file".into(),
                    parameters: r#"{"type":"object","properties":{"path":{"type":"string"}}}"#
                        .into(),
                }],
                max_output_tokens: None,
                temperature: None,
                prompt_cache_key: None,
            },
        )
        .unwrap();
        assert!(response.message.content.is_none());
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(response.message.tool_calls[0].id, "call_2");
        assert_eq!(response.message.tool_calls[0].name, "read_file");
        assert_eq!(
            response.message.tool_calls[0].arguments,
            r#"{"path":"notes.md"}"#
        );
        worker.join().unwrap();
    }

    #[test]
    fn streams_sse_chunks() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let request = server.recv().unwrap();
            request
                .respond(
                    tiny_http::Response::from_string(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("content-type", "text/event-stream").unwrap(),
                    ),
                )
                .unwrap();
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "umie", "laya");
        let stream = api::Host::open_stream(
            &mut host,
            api::Request {
                model: "laya".into(),
                messages: vec![],
                tools: Vec::new(),
                max_output_tokens: None,
                temperature: None,
                prompt_cache_key: None,
            },
        )
        .unwrap();
        let chunk = api::HostCompletionStream::next(&mut host, stream, 1000)
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&chunk.data).contains("data:"));
        worker.join().unwrap();
    }

    #[test]
    fn embeds_through_an_upstream() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = server.server_addr().to_ip().unwrap();
        let worker = thread::spawn(move || {
            let mut request = server.recv().unwrap();
            assert!(request.url().ends_with("/embeddings"));
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let body: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(body["input"].as_array().unwrap().len(), 2);
            assert_eq!(body["dimensions"], 2);
            request
                .respond(
                    tiny_http::Response::from_string(
                        r#"{"model":"tier/embed","data":[{"index":1,"embedding":[3.0,4.0]},{"index":0,"embedding":[1.0,2.0]}],"usage":{"prompt_tokens":4,"total_tokens":4}}"#,
                    )
                    .with_header(
                        tiny_http::Header::from_bytes("content-type", "application/json").unwrap(),
                    ),
                )
                .unwrap();
        });
        let mut host = InferenceHost::new(format!("http://{address}"), None, "umie", "tier/embed");
        let response = api::Host::embed(
            &mut host,
            api::EmbedRequest {
                model: "tier/embed".into(),
                inputs: vec!["first".into(), "second".into()],
                dimensions: Some(2),
                prompt_cache_key: None,
            },
        )
        .unwrap();
        assert_eq!(response.model, "tier/embed");
        assert_eq!(response.vectors, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
        assert_eq!(response.usage.unwrap().total_tokens, 4);
        worker.join().unwrap();
    }
}

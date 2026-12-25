// SPDX-License-Identifier: MIT OR Apache-2.0
//! loam-image: generic external image runtime for loamd.
//!
//! The default external runtime loamd spawns for a source-image Spore
//! (no compiled module) when no `--image-runtime` is configured.
//! Protocol contract: docs/image-host.md ("External command runtime").
//!
//! loamd spawns this binary for a source-image Spore and speaks JSON
//! lines on stdin/stdout: {"op":"start","id":...,"plan":...},
//! {"op":"eval","source":...}, {"op":"status"}, {"op":"stop"}.
//! Each response is one JSON line: {"ok":true,"result":...} or
//! {"ok":false,"error":...}.
//!
//! The runtime owns one canonical `soil-lang --repl` child, preloads
//! every *.soil file in the Spore directory (LOAM_IMAGE_SPORE), and
//! evaluates forms against that persistent image. It is a transport,
//! not a second evaluator: all Soil semantics live in soil-lang.
//!
//! Env: LOAM_IMAGE_SPORE (spore dir), LOAM_IMAGE_WORKSPACE,
//! LOAM_IMAGE_SOIL_LANG (soil-lang path override).

use std::collections::VecDeque;
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

// ---------- minimal JSON string extraction / escaping (std only) ----------

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Extract a top-level string field `"key": "..."` from a JSON object line.
/// Sufficient for loamd's request shapes (op/id/source/path are strings).
fn json_string_field(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut search = line;
    loop {
        let at = search.find(&needle)?;
        let rest = &search[at + needle.len()..];
        let rest = rest.trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                return Some(parse_json_string(rest));
            }
            return None;
        }
        search = &search[at + needle.len()..];
    }
}

fn parse_json_string(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('b') => out.push('\u{0008}'),
                Some('f') => out.push('\u{000c}'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if let Ok(n) = u32::from_str_radix(&hex, 16) {
                        if (0xD800..0xDC00).contains(&n) {
                            // surrogate pair
                            let it = chars.by_ref();
                            if it.next() == Some('\\') && it.next() == Some('u') {
                                let hex2: String = it.take(4).collect();
                                if let Ok(m) = u32::from_str_radix(&hex2, 16) {
                                    let cp = 0x10000 + ((n - 0xD800) << 10) + (m - 0xDC00);
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                        continue;
                                    }
                                }
                            }
                            out.push('\u{fffd}');
                        } else if let Some(ch) = char::from_u32(n) {
                            out.push(ch);
                        }
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            c => out.push(c),
        }
    }
    out
}

fn ok_result(result_json: &str) -> String {
    format!("{{\"ok\":true,\"result\":{result_json}}}")
}
fn err_result(error: &str) -> String {
    format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(error))
}

// ---------- soil-lang child ----------

struct Image {
    session: String,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Option<Receiver<Vec<u8>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    loaded: Vec<String>,
}

fn soil_lang_path() -> PathBuf {
    if let Ok(p) = std::env::var("LOAM_IMAGE_SOIL_LANG")
        .or_else(|_| std::env::var("SOIL_IMAGE_SOIL_LANG"))
    {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        for cand in [
            format!("{home}/.local/bin/soil-lang"),
            format!("{home}/.local/share/soil/bin/soil-lang"),
        ] {
            if PathBuf::from(&cand).exists() {
                return PathBuf::from(cand);
            }
        }
    }
    PathBuf::from("soil-lang")
}

fn spore_soil_files() -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(dir) = std::env::var("LOAM_IMAGE_SPORE") {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "soil") {
                    files.push(p);
                }
            }
        }
    }
    files.sort();
    files
}

impl Image {
    fn new(session: String) -> Self {
        Image {
            session,
            child: None,
            stdin: None,
            rx: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
            loaded: Vec::new(),
        }
    }

    fn child_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    fn stop_child(&mut self) {
        self.stdin.take();
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.rx.take();
        self.loaded.clear();
    }

    fn spawn_child(&mut self) -> Result<(), String> {
        let soil_lang = soil_lang_path();
        let files = spore_soil_files();
        let mut cmd = Command::new(&soil_lang);
        cmd.arg("--repl");
        if let Ok(ws) = std::env::var("LOAM_IMAGE_WORKSPACE") {
            if !ws.trim().is_empty() {
                cmd.arg("--workspace-root").arg(&ws);
            }
        }
        for f in &files {
            cmd.arg(f);
        }
        if let Ok(dir) = std::env::var("LOAM_IMAGE_SPORE") {
            cmd.current_dir(&dir);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn soil-lang {}: {e}", soil_lang.display()))?;
        let stdin = child.stdin.take().ok_or("child has no stdin")?;
        let mut stdout = child.stdout.take().ok_or("child has no stdout")?;
        let stderr = child.stderr.take().ok_or("child has no stderr")?;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            let mut buf = [0u8; 65536];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        let tail = Arc::clone(&self.stderr_tail);
        thread::spawn(move || {
            let reader = io::BufReader::new(stderr);
            for line in reader.lines() {
                if let Ok(line) = line {
                    if let Ok(mut t) = tail.lock() {
                        t.push_back(line);
                        while t.len() > 20 {
                            t.pop_front();
                        }
                    }
                }
            }
        });
        self.child = Some(child);
        self.stdin = Some(stdin);
        self.rx = Some(rx);
        self.loaded = files.iter().map(|f| f.display().to_string()).collect();
        // Drain the initial prompt / load chatter.
        let _ = self.read_until_quiet(Duration::from_secs(10), Duration::from_millis(500));
        if !self.child_alive() {
            let tail = self.err_tail();
            self.stop_child();
            return Err(format!("soil-lang exited during load: {tail}"));
        }
        Ok(())
    }

    fn ensure_child(&mut self) -> Result<(), String> {
        if self.child_alive() && self.stdin.is_some() && self.rx.is_some() {
            return Ok(());
        }
        self.stop_child();
        self.spawn_child()
    }

    fn err_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|t| t.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }

    fn read_until_quiet(&mut self, timeout: Duration, quiet: Duration) -> String {
        let Some(rx) = self.rx.as_ref() else {
            return String::new();
        };
        let deadline = Instant::now() + timeout;
        let mut buf: Vec<u8> = Vec::new();
        let mut last = Instant::now();
        loop {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let wait = quiet.min(deadline.saturating_duration_since(now));
            match rx.recv_timeout(wait) {
                Ok(chunk) => {
                    buf.extend_from_slice(&chunk);
                    last = Instant::now();
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !buf.is_empty() && last.elapsed() >= quiet {
                        break;
                    }
                    if buf.is_empty() && now >= deadline {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn command(&mut self, source: &str, timeout: Duration) -> Result<String, String> {
        let _ = self.read_until_quiet(Duration::from_millis(30), Duration::from_millis(10));
        match self.stdin.as_mut() {
            Some(stdin) => stdin
                .write_all(source.trim_end_matches('\n').as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .map_err(|e| format!("image runtime stdin: {e}"))?,
            None => return Err("image runtime stdin closed".into()),
        }
        let text = self.read_until_quiet(timeout, Duration::from_millis(500));
        let mut lines: Vec<String> = Vec::new();
        for raw in text.lines() {
            let mut line = raw;
            if let Some(rest) = line.strip_prefix("... ") {
                line = rest;
            } else if let Some(rest) = line.strip_prefix("> ") {
                line = rest;
            }
            if !line.trim().is_empty() && line.trim() != ">" {
                lines.push(line.to_string());
            }
        }
        let mut result = match lines.pop() {
            Some(line) => line,
            None => {
                let tail = self.err_tail();
                return Err(if tail.trim().is_empty() {
                    "image eval returned no value".into()
                } else {
                    tail
                });
            }
        };
        while let Some(stripped) = result.strip_suffix("> ") {
            result = stripped.trim_end().to_string();
        }
        if result.starts_with("Error:") || result.starts_with("Error ") {
            return Err(result);
        }
        Ok(result)
    }

    fn eval(&mut self, source: &str) -> Result<String, String> {
        self.ensure_child()?;
        let r = self.command(source, Duration::from_secs(30));
        if r.is_err() && !self.child_alive() {
            self.stop_child();
        }
        r
    }
}

fn main() {
    let stdin = io::stdin();
    let mut image: Option<Image> = None;
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let op = json_string_field(&line, "op").unwrap_or_default();
        let id = json_string_field(&line, "id").unwrap_or_else(|| "image".into());
        let response = match op.as_str() {
            "start" | "attach" => {
                if let Some(mut old) = image.take() {
                    old.stop_child();
                }
                let mut img = Image::new(id.clone());
                match img.ensure_child() {
                    Ok(()) => {
                        let loaded: Vec<String> = img
                            .loaded
                            .iter()
                            .map(|p| format!("\"{}\"", json_escape(p)))
                            .collect();
                        image = Some(img);
                        ok_result(&format!(
                            "{{\"session\":\"{}\",\"image\":\"{}\",\"existing\":false,\"loaded\":[{}]}}",
                            json_escape(&id),
                            json_escape(&id),
                            loaded.join(",")
                        ))
                    }
                    Err(e) => err_result(&e),
                }
            }
            "eval" => {
                let source = json_string_field(&line, "source").unwrap_or_default();
                match image.as_mut() {
                    Some(img) => match img.eval(&source) {
                        Ok(result) => ok_result(&format!(
                            "{{\"session\":\"{}\",\"result\":\"{}\"}}",
                            json_escape(&img.session),
                            json_escape(&result)
                        )),
                        Err(e) => err_result(&e),
                    },
                    None => err_result("not attached"),
                }
            }
            "load" => {
                let path = json_string_field(&line, "path").unwrap_or_default();
                match image.as_mut() {
                    Some(img) => {
                        let form = format!("(load \"{}\")", path.replace('\\', "\\\\").replace('"', "\\\""));
                        match img.eval(&form) {
                            Ok(result) => ok_result(&format!(
                                "{{\"session\":\"{}\",\"loaded\":\"{}\",\"result\":\"{}\"}}",
                                json_escape(&img.session),
                                json_escape(&path),
                                json_escape(&result)
                            )),
                            Err(e) => err_result(&e),
                        }
                    }
                    None => err_result("not attached"),
                }
            }
            "status" => match image.as_mut() {
                Some(img) => {
                    let alive = img.child_alive();
                    let pid = img.child.as_ref().map(|c| c.id()).unwrap_or(0);
                    let loaded: Vec<String> = img
                        .loaded
                        .iter()
                        .map(|p| format!("\"{}\"", json_escape(p)))
                        .collect();
                    ok_result(&format!(
                        "{{\"session\":\"{}\",\"attached\":true,\"child_alive\":{},\"child_pid\":{},\"loaded\":[{}]}}",
                        json_escape(&img.session),
                        alive,
                        pid,
                        loaded.join(",")
                    ))
                }
                None => err_result("not attached"),
            },
            "detach" | "stop" => match image.take() {
                Some(mut img) => {
                    let session = img.session.clone();
                    img.stop_child();
                    ok_result(&format!(
                        "{{\"session\":\"{}\",\"detached\":true}}",
                        json_escape(&session)
                    ))
                }
                None => err_result("not attached"),
            },
            _ => err_result(&format!("unsupported op {op}")),
        };
        println!("{response}");
        let _ = io::stdout().flush();
        if op == "stop" || op == "detach" {
            // loamd kills the child after stop; exiting cleanly is fine too,
            // but stay alive in case the same runtime is re-attached.
        }
    }
    if let Some(mut img) = image.take() {
        img.stop_child();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_string_fields() {
        let line = r#"{"op":"eval","id":"ribbon-lab","source":"(+ 1 2)"}"#;
        assert_eq!(json_string_field(line, "op").as_deref(), Some("eval"));
        assert_eq!(json_string_field(line, "id").as_deref(), Some("ribbon-lab"));
        assert_eq!(json_string_field(line, "source").as_deref(), Some("(+ 1 2)"));
        assert_eq!(json_string_field(line, "missing"), None);
    }

    #[test]
    fn parses_escapes_and_unicode() {
        let line = r#"{"source":"(list \"a\\nb\" \u00e9)"}"#;
        assert_eq!(
            json_string_field(line, "source").as_deref(),
            Some("(list \"a\\nb\" \u{e9})")
        );
    }

    #[test]
    fn escapes_output() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        assert_eq!(err_result("boom"), "{\"ok\":false,\"error\":\"boom\"}");
    }
}

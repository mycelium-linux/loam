//! Torrent metainfo and magnet parsing. Only the fields this adapter uses are
//! interpreted; the raw `info` bytes are retained because the info hash is over
//! those bytes, not over a re-encoding.

use std::net::SocketAddr;

use sha1::{Digest, Sha1};

use crate::{Error, bencode, hex};

/// One file described by a torrent, with its byte range in the concatenated
/// torrent byte stream. Pieces span files; this is the mapping used to split a
/// verified stream back into safe relative paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentFile {
    /// Validated relative path components. Never absolute, `.`, `..`, empty or
    /// containing a path separator.
    pub path: Vec<String>,
    pub length: u64,
    pub offset: u64,
}

impl TorrentFile {
    pub fn relative_path(&self) -> String {
        self.path.join("/")
    }
}

/// A byte range of one piece that belongs to one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PieceExtent {
    pub file_index: usize,
    pub file_offset: u64,
    pub piece_offset: usize,
    pub length: usize,
}

/// A parsed `.torrent` (BEP 3) or magnet-derived metainfo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TorrentMeta {
    pub info_hash: [u8; 20],
    pub info_bytes: Vec<u8>,
    pub name: String,
    pub piece_length: u32,
    pub pieces: Vec<[u8; 20]>,
    pub total_length: u64,
    pub trackers: Vec<String>,
    /// The single file's name, or the root directory name for a multi-file
    /// torrent. Staging uses a sanitized version of this value.
    pub file_name: String,
    /// True when the torrent came from `info.files` rather than `info.length`.
    pub multi_file: bool,
    /// Files in torrent order. A single-file torrent has one entry at offset 0.
    pub files: Vec<TorrentFile>,
}

impl TorrentMeta {
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        let root = bencode::parse(bytes)?;
        let info = root
            .get(b"info")
            .ok_or_else(|| Error::InvalidTorrent("missing info dictionary".into()))?;
        let info_bytes = bytes[info.start..info.end].to_vec();
        let info_hash = hash_info(&info_bytes);
        let trackers = trackers_from_root(&root);
        Self::from_info(info_bytes, info_hash, trackers, None)
    }

    pub fn from_info(
        info_bytes: Vec<u8>,
        info_hash: [u8; 20],
        mut trackers: Vec<String>,
        name_hint: Option<String>,
    ) -> Result<Self, Error> {
        let parsed = bencode::parse(&info_bytes)?;
        if parsed.as_dict().is_none() {
            return Err(Error::InvalidTorrent("info is not a dictionary".into()));
        }
        let piece_length = unsigned(parsed.get(b"piece length"), "piece length")?;
        if piece_length == 0 {
            return Err(Error::InvalidTorrent(
                "piece length must be greater than zero".into(),
            ));
        }
        let pieces_bytes = parsed
            .get(b"pieces")
            .and_then(bencode::Spanned::as_bytes)
            .ok_or_else(|| Error::InvalidTorrent("missing pieces".into()))?;
        if pieces_bytes.len() % 20 != 0 {
            return Err(Error::InvalidTorrent(
                "pieces length is not a multiple of 20".into(),
            ));
        }
        let pieces: Vec<[u8; 20]> = pieces_bytes.as_chunks::<20>().0.to_vec();
        let file_name = parsed
            .get(b"name.utf-8")
            .or_else(|| parsed.get(b"name"))
            .and_then(bencode::Spanned::as_bytes)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .map(ToOwned::to_owned)
            .or(name_hint)
            .ok_or_else(|| Error::InvalidTorrent("missing name".into()))?;
        let (multi_file, files, total_length) = if let Some(files_value) = parsed.get(b"files") {
            let files = parse_files(files_value)?;
            let total = files.iter().try_fold(0u64, |total, file| {
                total
                    .checked_add(file.length)
                    .ok_or_else(|| Error::InvalidTorrent("total file length overflow".into()))
            })?;
            (true, files, total)
        } else {
            let length = unsigned(parsed.get(b"length"), "length")?;
            let path = validate_path_component(file_name.as_bytes(), "file name")?;
            (
                false,
                vec![TorrentFile {
                    path: vec![path],
                    length,
                    offset: 0,
                }],
                length,
            )
        };
        let expected_pieces = if total_length == 0 {
            0
        } else {
            total_length.div_ceil(piece_length) as usize
        };
        if pieces.len() != expected_pieces {
            return Err(Error::InvalidTorrent(format!(
                "{} piece hashes for {total_length} bytes at {piece_length}/piece",
                pieces.len()
            )));
        }
        let piece_length = u32::try_from(piece_length)
            .map_err(|_| Error::InvalidTorrent("piece length exceeds u32".into()))?;
        let name = file_name.clone();
        trackers.sort();
        trackers.dedup();
        Ok(Self {
            info_hash,
            info_bytes,
            name,
            piece_length,
            pieces,
            total_length,
            trackers,
            file_name,
            multi_file,
            files,
        })
    }

    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    pub fn piece_size(&self, index: usize) -> usize {
        let offset = index as u64 * u64::from(self.piece_length);
        (self.total_length - offset).min(u64::from(self.piece_length)) as usize
    }

    /// Map one piece's byte interval onto the file(s) it overlaps. A piece can
    /// cross any number of file boundaries.
    pub fn piece_extents(&self, index: usize) -> Vec<PieceExtent> {
        if index >= self.piece_count() {
            return Vec::new();
        }
        let piece_start = index as u64 * u64::from(self.piece_length);
        let piece_end = piece_start + self.piece_size(index) as u64;
        let mut extents = Vec::new();
        for (file_index, file) in self.files.iter().enumerate() {
            let file_start = file.offset;
            let file_end = file.offset + file.length;
            let start = piece_start.max(file_start);
            let end = piece_end.min(file_end);
            if start < end {
                extents.push(PieceExtent {
                    file_index,
                    file_offset: start - file_start,
                    piece_offset: (start - piece_start) as usize,
                    length: (end - start) as usize,
                });
            }
        }
        extents
    }

    pub fn info_hash_hex(&self) -> String {
        hex::encode(&self.info_hash)
    }

    pub fn verify_piece(&self, index: usize, bytes: &[u8]) -> bool {
        let Some(expected) = self.pieces.get(index) else {
            return false;
        };
        if bytes.len() != self.piece_size(index) {
            return false;
        }
        let actual = Sha1::digest(bytes);
        actual.as_slice() == expected
    }
}

fn parse_files(value: &bencode::Spanned) -> Result<Vec<TorrentFile>, Error> {
    let bencode::Value::List(list) = &value.value else {
        return Err(Error::InvalidTorrent("files is not a list".into()));
    };
    if list.is_empty() {
        return Err(Error::InvalidTorrent("files list is empty".into()));
    }
    if list.len() > 10_000 {
        return Err(Error::InvalidTorrent(
            "files list exceeds 10000 entries".into(),
        ));
    }
    let mut files = Vec::with_capacity(list.len());
    let mut offset = 0u64;
    let mut seen = std::collections::BTreeSet::new();
    for entry in list {
        let length = unsigned(entry.get(b"length"), "file length")?;
        let path_value = entry
            .get(b"path.utf-8")
            .or_else(|| entry.get(b"path"))
            .ok_or_else(|| Error::InvalidTorrent("file entry is missing path".into()))?;
        let bencode::Value::List(components) = &path_value.value else {
            return Err(Error::InvalidTorrent("file path is not a list".into()));
        };
        if components.is_empty() {
            return Err(Error::InvalidTorrent("file path is empty".into()));
        }
        if components.len() > 64 {
            return Err(Error::InvalidTorrent(
                "file path has more than 64 components".into(),
            ));
        }
        let mut path = Vec::with_capacity(components.len());
        let mut path_len = 0usize;
        for component in components {
            let bytes = component
                .as_bytes()
                .ok_or_else(|| Error::InvalidTorrent("file path component is not bytes".into()))?;
            let component = validate_path_component(bytes, "file path component")?;
            path_len = path_len
                .checked_add(component.len() + 1)
                .ok_or_else(|| Error::InvalidTorrent("file path length overflow".into()))?;
            if path_len > 1024 {
                return Err(Error::InvalidTorrent("file path exceeds 1024 bytes".into()));
            }
            path.push(component);
        }
        // Reject duplicates and a file path that is also another file's parent
        // directory; either would make safe materialization ambiguous.
        for prefix_len in 1..path.len() {
            if seen.contains(&path[..prefix_len]) {
                return Err(Error::InvalidTorrent(format!(
                    "file path {} conflicts with another file path",
                    path.join("/")
                )));
            }
        }
        if !seen.insert(path.clone()) {
            return Err(Error::InvalidTorrent(format!(
                "duplicate file path {}",
                path.join("/")
            )));
        }
        files.push(TorrentFile {
            path,
            length,
            offset,
        });
        offset = offset
            .checked_add(length)
            .ok_or_else(|| Error::InvalidTorrent("total file length overflow".into()))?;
    }
    Ok(files)
}

fn validate_path_component(bytes: &[u8], field: &str) -> Result<String, Error> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::InvalidTorrent(format!("{field} is not utf-8")))?;
    if text.is_empty() || text == "." || text == ".." {
        return Err(Error::InvalidTorrent(format!(
            "unsafe {field} component {text:?}"
        )));
    }
    if text.len() > 255 {
        return Err(Error::InvalidTorrent(format!(
            "{field} component exceeds 255 bytes"
        )));
    }
    if text.chars().any(|character| {
        character == '/'
            || character == '\\'
            || character == ':'
            || character == '\0'
            || character.is_control()
    }) {
        return Err(Error::InvalidTorrent(format!(
            "unsafe character in {field} {text:?}"
        )));
    }
    Ok(text.to_owned())
}

fn trackers_from_root(root: &bencode::Spanned) -> Vec<String> {
    let mut trackers = Vec::new();
    if let Some(announce) = root.get(b"announce").and_then(bencode::Spanned::as_bytes)
        && let Ok(value) = std::str::from_utf8(announce)
    {
        trackers.push(value.to_owned());
    }
    if let Some(bencode::Value::List(list)) = root.get(b"announce-list").map(|value| &value.value) {
        for tier in list {
            let bencode::Value::List(tier) = &tier.value else {
                continue;
            };
            for tracker in tier {
                if let Some(bytes) = tracker.as_bytes()
                    && let Ok(value) = std::str::from_utf8(bytes)
                {
                    trackers.push(value.to_owned());
                }
            }
        }
    }
    trackers
}

fn unsigned(value: Option<&bencode::Spanned>, field: &str) -> Result<u64, Error> {
    let Some(bencode::Value::Int(value)) = value.map(|value| &value.value) else {
        return Err(Error::InvalidTorrent(format!("{field} is not an integer")));
    };
    u64::try_from(*value)
        .map_err(|_| Error::InvalidTorrent(format!("{field} is negative or too large")))
}

fn hash_info(info_bytes: &[u8]) -> [u8; 20] {
    let mut hash = [0u8; 20];
    hash.copy_from_slice(Sha1::digest(info_bytes).as_slice());
    hash
}

/// A parsed magnet link. Metadata may be absent; `info_hash` is always present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Magnet {
    pub uri: String,
    pub info_hash: [u8; 20],
    pub display_name: Option<String>,
    pub trackers: Vec<String>,
    pub peers: Vec<SocketAddr>,
}

impl Magnet {
    pub fn parse(uri: &str) -> Result<Self, Error> {
        let Some(query) = uri.strip_prefix("magnet:?") else {
            return Err(Error::InvalidMagnet("not a magnet URI".into()));
        };
        let mut info_hash = None;
        let mut display_name = None;
        let mut trackers = Vec::new();
        let mut peers = Vec::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let value = percent_decode(value)?;
            match key {
                "xt" => {
                    let value = String::from_utf8(value)
                        .map_err(|_| Error::InvalidMagnet("xt is not utf-8".into()))?;
                    info_hash = Some(parse_btih(&value)?);
                }
                "dn" => {
                    display_name = Some(
                        String::from_utf8(value)
                            .map_err(|_| Error::InvalidMagnet("dn is not utf-8".into()))?,
                    );
                }
                "tr" => {
                    trackers.push(
                        String::from_utf8(value)
                            .map_err(|_| Error::InvalidMagnet("tr is not utf-8".into()))?,
                    );
                }
                "x.pe" => {
                    let text = String::from_utf8(value)
                        .map_err(|_| Error::InvalidMagnet("x.pe is not utf-8".into()))?;
                    if let Ok(addr) = text.parse::<SocketAddr>() {
                        peers.push(addr);
                    }
                }
                _ => {}
            }
        }
        trackers.sort();
        trackers.dedup();
        peers.sort();
        peers.dedup();
        Ok(Self {
            uri: uri.to_owned(),
            info_hash: info_hash.ok_or_else(|| Error::InvalidMagnet("missing urn:btih".into()))?,
            display_name,
            trackers,
            peers,
        })
    }

    pub fn info_hash_hex(&self) -> String {
        hex::encode(&self.info_hash)
    }
}

fn parse_btih(value: &str) -> Result<[u8; 20], Error> {
    let Some(hash) = value.strip_prefix("urn:btih:") else {
        return Err(Error::InvalidMagnet("xt is not urn:btih".into()));
    };
    if hash.len() == 40 {
        return hex::decode_20(hash);
    }
    if hash.len() == 32 {
        return base32_decode_20(hash);
    }
    Err(Error::InvalidMagnet(
        "btih must be 40 hex or 32 base32".into(),
    ))
}

fn percent_decode(value: &str) -> Result<Vec<u8>, Error> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = *bytes
                    .get(index + 1)
                    .ok_or_else(|| Error::InvalidMagnet("truncated percent escape".into()))?;
                let low = *bytes
                    .get(index + 2)
                    .ok_or_else(|| Error::InvalidMagnet("truncated percent escape".into()))?;
                out.push((hex_value(high)? << 4) | hex_value(low)?);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Result<u8, Error> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::InvalidMagnet("invalid percent escape".into())),
    }
}

fn base32_decode_20(value: &str) -> Result<[u8; 20], Error> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u64;
    let mut bit_count = 0u32;
    let mut out = Vec::with_capacity(20);
    for byte in value.bytes() {
        let digit = ALPHABET
            .iter()
            .position(|candidate| *candidate == byte.to_ascii_uppercase())
            .ok_or_else(|| Error::InvalidMagnet("invalid base32".into()))?
            as u64;
        bits = (bits << 5) | digit;
        bit_count += 5;
        while bit_count >= 8 {
            out.push((bits >> (bit_count - 8)) as u8);
            bit_count -= 8;
        }
    }
    out.try_into()
        .map_err(|_| Error::InvalidMagnet("base32 did not decode to 20 bytes".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &[u8] = b"d6:lengthi3e4:name4:test12:piece lengthi2e6:pieces40:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaae";

    fn torrent_bytes() -> Vec<u8> {
        let mut bytes = b"d8:announce22:http://127.0.0.1/track4:info".to_vec();
        bytes.extend_from_slice(INFO);
        bytes.push(b'e');
        bytes
    }

    #[test]
    fn parses_a_single_file_torrent() {
        let meta = TorrentMeta::parse(&torrent_bytes()).unwrap();
        assert_eq!(meta.name, "test");
        assert_eq!(meta.total_length, 3);
        assert_eq!(meta.piece_count(), 2);
        assert_eq!(meta.trackers, vec!["http://127.0.0.1/track"]);
        assert_eq!(meta.piece_size(1), 1);
    }

    #[test]
    fn parses_hex_and_base32_magnets() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let magnet = Magnet::parse(&format!(
            "magnet:?xt=urn:btih:{hash}&dn=hello%20world&tr=http%3A%2F%2Ft"
        ))
        .unwrap();
        assert_eq!(magnet.info_hash_hex(), hash);
        assert_eq!(magnet.display_name.as_deref(), Some("hello world"));
        assert_eq!(magnet.trackers, vec!["http://t"]);

        let base32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let magnet = Magnet::parse(&format!("magnet:?xt=urn:btih:{base32}")).unwrap();
        assert_eq!(magnet.info_hash, hex::decode_20(hash).unwrap());
    }

    fn multi_file_info(files: &[(&[&str], u64)]) -> Vec<u8> {
        let mut file_entries = Vec::new();
        for (path, length) in files {
            let components = path
                .iter()
                .map(|component| bencode::Spanned {
                    value: bencode::bytes(component.as_bytes().to_vec()),
                    start: 0,
                    end: 0,
                })
                .collect();
            file_entries.push(bencode::Spanned {
                value: bencode::dict([
                    (b"length".to_vec(), bencode::int(*length as i64)),
                    (b"path".to_vec(), bencode::Value::List(components)),
                ]),
                start: 0,
                end: 0,
            });
        }
        let info = bencode::dict([
            (b"files".to_vec(), bencode::Value::List(file_entries)),
            (b"name".to_vec(), bencode::bytes(b"root".to_vec())),
            (b"piece length".to_vec(), bencode::int(3)),
            (b"pieces".to_vec(), bencode::bytes(vec![0u8; 20 * 2])),
        ]);
        bencode::encoded(&info)
    }

    #[test]
    fn parses_multi_file_torrents_and_maps_pieces_across_files() {
        let info = multi_file_info(&[(&["dir", "a.bin"], 4), (&["b.bin"], 2)]);
        let meta = TorrentMeta::from_info(
            info.clone(),
            *Sha1::digest(&info).as_ref(),
            Vec::new(),
            None,
        )
        .unwrap();
        assert!(meta.multi_file);
        assert_eq!(meta.total_length, 6);
        assert_eq!(meta.files.len(), 2);
        assert_eq!(meta.files[0].relative_path(), "dir/a.bin");
        assert_eq!(meta.files[1].offset, 4);
        let extents = meta.piece_extents(1);
        assert_eq!(extents.len(), 2);
        assert_eq!(extents[0].file_index, 0);
        assert_eq!(extents[0].file_offset, 3);
        assert_eq!(extents[0].length, 1);
        assert_eq!(extents[1].file_index, 1);
        assert_eq!(extents[1].piece_offset, 1);
        assert_eq!(extents[1].length, 2);
    }

    #[test]
    fn rejects_unsafe_or_conflicting_multi_file_paths() {
        for files in [
            vec![(&[".."][..], 1)],
            vec![(&["/abs"][..], 1)],
            vec![(&["a/b"][..], 1)],
            vec![(&["a\\b"][..], 1)],
            vec![(&[""][..], 1)],
            vec![(&["a"][..], 1), (&["a"][..], 1)],
            vec![(&["a"][..], 1), (&["a", "b"][..], 1)],
        ] {
            let info = multi_file_info(&files);
            let meta = TorrentMeta::from_info(
                info.clone(),
                *Sha1::digest(&info).as_ref(),
                Vec::new(),
                None,
            );
            assert!(matches!(meta, Err(Error::InvalidTorrent(_))), "{files:?}");
        }
    }

    #[test]
    fn rejects_zero_piece_length() {
        let info = b"d6:lengthi1e4:name1:x12:piece lengthi0e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let meta = TorrentMeta::from_info(info.to_vec(), [0; 20], Vec::new(), None);
        assert!(matches!(meta, Err(Error::InvalidTorrent(_))));
    }
}

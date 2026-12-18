//! The small bencode subset BitTorrent needs: dictionaries, lists, byte
//! strings and integers. Every parsed value keeps its byte span so the raw
//! `info` dictionary can be hashed exactly as it appeared on the wire.

use std::collections::BTreeMap;

use crate::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Spanned>),
    Dict(BTreeMap<Vec<u8>, Spanned>),
}

/// A parsed value plus the half-open byte range it occupied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spanned {
    pub value: Value,
    pub start: usize,
    pub end: usize,
}

impl Value {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, Spanned>> {
        match self {
            Self::Dict(dict) => Some(dict),
            _ => None,
        }
    }
}

impl Spanned {
    pub fn as_bytes(&self) -> Option<&[u8]> {
        self.value.as_bytes()
    }

    pub fn as_int(&self) -> Option<i64> {
        self.value.as_int()
    }

    pub fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, Spanned>> {
        self.value.as_dict()
    }

    pub fn get(&self, key: &[u8]) -> Option<&Spanned> {
        self.as_dict().and_then(|dict| dict.get(key))
    }
}

/// Parse one complete bencoded value. Trailing bytes are rejected: a torrent
/// file or metadata blob has exactly one value.
pub fn parse(bytes: &[u8]) -> Result<Spanned, Error> {
    let (value, consumed) = parse_prefix(bytes)?;
    if consumed != bytes.len() {
        return Err(Error::Bencode(format!(
            "trailing bytes after value at {consumed}"
        )));
    }
    Ok(value)
}

/// Parse one value and return it plus how many bytes it consumed. Extension
/// messages put a bencoded header in front of raw metadata bytes, so the
/// caller needs the boundary rather than a trailing-byte rejection.
pub fn parse_prefix(bytes: &[u8]) -> Result<(Spanned, usize), Error> {
    let mut parser = Parser { bytes, cursor: 0 };
    let value = parser.value()?;
    Ok((value, parser.cursor))
}

struct Parser<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl Parser<'_> {
    fn value(&mut self) -> Result<Spanned, Error> {
        let start = self.cursor;
        let tag = *self
            .bytes
            .get(self.cursor)
            .ok_or_else(|| Error::Bencode("unexpected end of input".into()))?;
        let value = match tag {
            b'i' => {
                self.cursor += 1;
                let end = self.find(b'e')?;
                let text = std::str::from_utf8(&self.bytes[self.cursor..end])
                    .map_err(|_| Error::Bencode("non-utf8 integer".into()))?;
                let value = text
                    .parse::<i64>()
                    .map_err(|_| Error::Bencode(format!("bad integer {text:?}")))?;
                self.cursor = end + 1;
                Value::Int(value)
            }
            b'l' => {
                self.cursor += 1;
                let mut list = Vec::new();
                while self.peek() != Some(b'e') {
                    list.push(self.value()?);
                }
                self.cursor += 1;
                Value::List(list)
            }
            b'd' => {
                self.cursor += 1;
                let mut dict = BTreeMap::new();
                while self.peek() != Some(b'e') {
                    let key = self.value()?;
                    let Value::Bytes(key) = key.value else {
                        return Err(Error::Bencode("dictionary key is not bytes".into()));
                    };
                    let value = self.value()?;
                    dict.insert(key, value);
                }
                self.cursor += 1;
                Value::Dict(dict)
            }
            b'0'..=b'9' => {
                let colon = self.find(b':')?;
                let text = std::str::from_utf8(&self.bytes[self.cursor..colon])
                    .map_err(|_| Error::Bencode("non-utf8 length".into()))?;
                let length = text
                    .parse::<usize>()
                    .map_err(|_| Error::Bencode(format!("bad byte-string length {text:?}")))?;
                self.cursor = colon + 1;
                let end = self
                    .cursor
                    .checked_add(length)
                    .filter(|end| *end <= self.bytes.len())
                    .ok_or_else(|| Error::Bencode("byte string exceeds input".into()))?;
                let bytes = self.bytes[self.cursor..end].to_vec();
                self.cursor = end;
                Value::Bytes(bytes)
            }
            _ => {
                return Err(Error::Bencode(format!(
                    "unexpected tag {:?} at {start}",
                    tag as char
                )));
            }
        };
        Ok(Spanned {
            value,
            start,
            end: self.cursor,
        })
    }

    fn find(&self, needle: u8) -> Result<usize, Error> {
        self.bytes[self.cursor..]
            .iter()
            .position(|byte| *byte == needle)
            .map(|offset| self.cursor + offset)
            .ok_or_else(|| Error::Bencode(format!("missing {:?}", needle as char)))
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.cursor).copied()
    }
}

/// Encode a value canonically (dictionary keys sorted).
pub fn encode(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Int(value) => {
            out.push(b'i');
            out.extend_from_slice(value.to_string().as_bytes());
            out.push(b'e');
        }
        Value::Bytes(bytes) => {
            out.extend_from_slice(bytes.len().to_string().as_bytes());
            out.push(b':');
            out.extend_from_slice(bytes);
        }
        Value::List(list) => {
            out.push(b'l');
            for value in list {
                encode(&value.value, out);
            }
            out.push(b'e');
        }
        Value::Dict(dict) => {
            out.push(b'd');
            for (key, value) in dict {
                encode(&Value::Bytes(key.clone()), out);
                encode(&value.value, out);
            }
            out.push(b'e');
        }
    }
}

pub fn encoded(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode(value, &mut out);
    out
}

#[cfg(test)]
pub fn bytes(value: impl Into<Vec<u8>>) -> Value {
    Value::Bytes(value.into())
}

pub fn int(value: i64) -> Value {
    Value::Int(value)
}

pub fn dict(entries: impl IntoIterator<Item = (impl Into<Vec<u8>>, Value)>) -> Value {
    Value::Dict(
        entries
            .into_iter()
            .map(|(key, value)| {
                (
                    key.into(),
                    Spanned {
                        value,
                        start: 0,
                        end: 0,
                    },
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_round_trips() {
        let input = b"d4:infod6:lengthi3e4:name4:test12:piece lengthi2e6:pieces20:aaaaaaaaaaaaaaaaaaaae4:spam3:egge";
        let parsed = parse(input).unwrap();
        let info = parsed.get(b"info").unwrap();
        assert_eq!(info.get(b"name").unwrap().as_bytes(), Some(&b"test"[..]));
        assert_eq!(info.get(b"length").unwrap().as_int(), Some(3));
        assert_eq!(encoded(&parsed.value), input.to_vec());
    }

    #[test]
    fn reports_trailing_bytes() {
        assert!(parse(b"i1ee").is_err());
    }

    #[test]
    fn parse_prefix_stops_at_header() {
        let input = b"d8:msg_typei1e5:piecei0eePAYLOAD";
        let (header, consumed) = parse_prefix(input).unwrap();
        assert_eq!(header.get(b"msg_type").unwrap().as_int(), Some(1));
        assert_eq!(&input[consumed..], b"PAYLOAD");
    }
}

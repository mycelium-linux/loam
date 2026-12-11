// SPDX-License-Identifier: MIT OR Apache-2.0
//! In-process `soil:records` host over `fungos-records`.
//!
//! This adapter is deliberately domain-free. It maps one book to the WIT
//! collection shape and scopes entity ids by collection. Devices, signals,
//! presence, and schemas live in `.soil`.

use std::path::Path;

use crate::sexp::Value;
use anyhow::{Context, Result};
use fungos_records::{Record, Store};

use crate::Host;

pub struct SoilRecordsHost {
    store: Store,
    book: String,
}

impl SoilRecordsHost {
    pub fn open(root: impl AsRef<Path>, book: impl Into<String>) -> Result<Self> {
        let root = root.as_ref();
        let store = Store::open(root, &root.join("device_id"))
            .with_context(|| format!("open records at {}", root.display()))?;
        Ok(Self {
            store,
            book: book.into(),
        })
    }

    pub fn book(&self) -> &str {
        &self.book
    }

    fn scoped(collection: &str, id: &str) -> String {
        if collection.is_empty() {
            id.to_string()
        } else {
            format!("{collection}:{id}")
        }
    }

    fn unscoped(collection: &str, entity_id: &str) -> String {
        if collection.is_empty() {
            entity_id.to_string()
        } else {
            entity_id
                .strip_prefix(&format!("{collection}:"))
                .unwrap_or(entity_id)
                .to_string()
        }
    }

    fn entry_value(collection: &str, record: Record) -> Value {
        let body = serde_json::to_vec(&record.fields).unwrap_or_default();
        Value::List(vec![
            pair(
                "key",
                Value::List(vec![
                    pair("collection", Value::String(collection.to_string())),
                    pair(
                        "id",
                        Value::String(Self::unscoped(collection, &record.entity_id)),
                    ),
                ]),
            ),
            pair("schema", Value::String(record.schema_id)),
            pair("revision", Value::Int(record.updated_hlc as i64)),
            pair("updated-at-ms", Value::Int(record.updated_hlc as i64)),
            pair("origin", Value::String(record.origin)),
            pair("deleted", Value::Bool(record.deleted)),
            pair(
                "body",
                Value::List(body.iter().map(|byte| Value::Int(*byte as i64)).collect()),
            ),
        ])
    }

    fn scan_page(
        &self,
        collection: &str,
        cursor: Option<String>,
        limit: usize,
    ) -> std::result::Result<Value, String> {
        // Entity ids sort by collection prefix, so seek to the collection's
        // range instead of reading the first N ids of the whole book and
        // filtering afterwards (which was both slow and lossy).
        let prefix = format!("{collection}:");
        let seek = match (&cursor, collection.is_empty()) {
            (Some(cursor), false) => Some(format!("{prefix}{cursor}")),
            (Some(cursor), true) => Some(cursor.clone()),
            (None, false) => Some(prefix.clone()),
            (None, true) => None,
        };
        let records = self
            .store
            .scan_records(&self.book, seek.as_deref(), limit.max(1) + 1)
            .map_err(|error| error.to_string())?;

        let mut entries = Vec::new();
        let mut next = None;
        for record in records {
            if !collection.is_empty() && !record.entity_id.starts_with(&prefix) {
                // Past the collection's contiguous range.
                break;
            }
            if entries.len() == limit {
                // This record belongs to the next page.
                next = Some(Self::unscoped(collection, &record.entity_id));
                break;
            }
            entries.push(Self::entry_value(collection, record));
        }
        Ok(page_value(entries, next))
    }

    fn get_entry(&self, collection: &str, id: &str) -> std::result::Result<Option<Value>, String> {
        self.store
            .get_optional(&self.book, &Self::scoped(collection, id))
            .map(|record| record.map(|record| Self::entry_value(collection, record)))
            .map_err(|error| error.to_string())
    }
}

impl Host for SoilRecordsHost {
    fn granted(&self, interface: &str, function: &str) -> bool {
        interface == "soil:records"
            && matches!(
                function,
                "scan" | "get" | "upsert" | "delete" | "changes" | "scan-packed" | "cas" | "compare-and-swap"
            )
    }

    fn call(
        &mut self,
        interface: &str,
        function: &str,
        args: &[Value],
    ) -> std::result::Result<Value, String> {
        if interface != "soil:records" {
            return Err(format!("unknown interface `{interface}`"));
        }

        match function {
            "scan" | "changes" => {
                let collection = args
                    .first()
                    .map(value_text)
                    .ok_or_else(|| "scan needs a collection".to_string())?;
                let cursor = args.get(1).and_then(|value| match value {
                    Value::Nil => None,
                    value => Some(value_text(value)),
                });
                let limit = args.get(2).and_then(Value::as_f64).unwrap_or(50.0) as usize;
                let page = self.scan_page(&collection, cursor, limit)?;
                Ok(ok(page))
            }
            "get" => {
                let key = args.first().ok_or_else(|| "get needs a key".to_string())?;
                let (collection, id) = parse_key(key)?;
                let found = self.get_entry(&collection, &id)?;
                Ok(match found {
                    Some(entry) => ok(entry),
                    None => err("not-found"),
                })
            }
            "upsert" => {
                let entry = args
                    .first()
                    .cloned()
                    .ok_or_else(|| "upsert needs an entry".to_string())?;
                let key = field_value(&entry, "key");
                let (collection, id) = parse_key(&key)?;
                let schema = field_value(&entry, "schema")
                    .as_str()
                    .unwrap_or("soil.record.v1")
                    .to_string();
                let fields = body_json(&field_value(&entry, "body"))?;
                self.store
                    .put_record(
                        &self.book,
                        &Self::scoped(&collection, &id),
                        &schema,
                        1,
                        fields,
                    )
                    .map_err(|error| error.to_string())?;
                Ok(match self.get_entry(&collection, &id)? {
                    Some(entry) => ok(entry),
                    None => err("io"),
                })
            }
            "delete" => {
                let key = args
                    .first()
                    .ok_or_else(|| "delete needs a key".to_string())?;
                let (collection, id) = parse_key(key)?;
                let Some(existing) = self.get_entry(&collection, &id)? else {
                    return Ok(err("not-found"));
                };
                let schema = field_value(&existing, "schema")
                    .as_str()
                    .unwrap_or("soil.record.v1")
                    .to_string();
                self.store
                    .delete_record(&self.book, &Self::scoped(&collection, &id), &schema, 1)
                    .map_err(|error| error.to_string())?;
                Ok(ok(Value::Nil))
            }
            "compare-and-swap" | "cas" => {
                let key = args
                    .first()
                    .ok_or_else(|| "compare-and-swap needs a key".to_string())?;
                let (collection, id) = parse_key(key)?;
                let expected = args.get(1).unwrap_or(&Value::Nil);
                let entry = args
                    .get(2)
                    .cloned()
                    .ok_or_else(|| "compare-and-swap needs an entry".to_string())?;
                let scoped = Self::scoped(&collection, &id);
                let current = self
                    .store
                    .get_optional(&self.book, &scoped)
                    .map_err(|error| error.to_string())?;
                let current_entry = current
                    .as_ref()
                    .map(|record| Self::entry_value(&collection, record.clone()));
                let matches = match version_parts(expected) {
                    None => current.as_ref().map(|record| record.deleted).unwrap_or(true),
                    Some((revision, origin)) => match &current {
                        None => return Ok(err("not-found")),
                        Some(record) => {
                            record.updated_hlc == revision && record.origin == origin
                        }
                    },
                };
                if !matches {
                    return Ok(ok(cas_value(
                        false,
                        current_entry.expect("a CAS conflict has a current entry"),
                    )));
                }
                let schema = field_value(&entry, "schema")
                    .as_str()
                    .filter(|schema| !schema.is_empty())
                    .map(str::to_string)
                    .or_else(|| current.as_ref().map(|record| record.schema_id.clone()))
                    .unwrap_or_else(|| "soil.record.v1".to_string());
                let deleted = matches!(field_value(&entry, "deleted"), Value::Bool(true));
                if deleted {
                    self.store
                        .delete_record(&self.book, &scoped, &schema, 1)
                        .map_err(|error| error.to_string())?;
                } else {
                    let fields = body_json(&field_value(&entry, "body"))?;
                    self.store
                        .put_record(&self.book, &scoped, &schema, 1, fields)
                        .map_err(|error| error.to_string())?;
                }
                let after = self.get_entry(&collection, &id)?;
                match after {
                    Some(entry) => Ok(ok(cas_value(true, entry))),
                    None => Ok(err("io")),
                }
            }
            "scan-packed" => Ok(err("unsupported")),
            other => Err(format!("unknown soil:records function `{other}`")),
        }
    }
}

fn parse_key(value: &Value) -> std::result::Result<(String, String), String> {
    let collection = field_value(value, "collection")
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "key needs a collection".to_string())?;
    let id = field_value(value, "id")
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| "key needs an id".to_string())?;
    Ok((collection, id))
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) | Value::Symbol(text) | Value::Keyword(text) => text.clone(),
        other => other.to_string(),
    }
}

fn version_parts(value: &Value) -> Option<(u64, String)> {
    if matches!(value, Value::Nil) {
        return None;
    }
    let revision = field_value(value, "revision").as_f64()? as u64;
    let origin = field_value(value, "origin").as_str()?.to_string();
    Some((revision, origin))
}

fn cas_value(applied: bool, entry: Value) -> Value {
    Value::List(vec![
        pair("applied", Value::Bool(applied)),
        pair("entry", entry),
    ])
}

fn body_json(value: &Value) -> std::result::Result<serde_json::Value, String> {
    let bytes = match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::Int(byte) if (0..=255).contains(byte) => Ok(*byte as u8),
                _ => Err("body must be a list of bytes".to_string()),
            })
            .collect::<std::result::Result<Vec<_>, _>>()?,
        Value::String(text) => text.as_bytes().to_vec(),
        _ => return Err("body must be a list of bytes or a string".to_string()),
    };
    serde_json::from_slice(&bytes).map_err(|error| format!("invalid JSON body: {error}"))
}

fn field_value(record: &Value, name: &str) -> Value {
    let Some(items) = record.as_list() else {
        return Value::Nil;
    };
    for item in items {
        let Some(pair) = item.as_list() else { continue };
        let field = pair
            .first()
            .and_then(|value| value.as_keyword().or_else(|| value.as_symbol()));
        if field == Some(name) {
            return pair.get(1).cloned().unwrap_or(Value::Nil);
        }
    }
    Value::Nil
}

fn pair(name: &str, value: Value) -> Value {
    Value::List(vec![Value::Keyword(name.to_string()), value])
}

fn page_value(entries: Vec<Value>, next: Option<String>) -> Value {
    Value::List(vec![
        pair("entries", Value::List(entries)),
        pair("next", match next {
            Some(cursor) => Value::String(cursor),
            None => Value::Nil,
        }),
    ])
}

fn ok(value: Value) -> Value {
    Value::List(vec![Value::Symbol("ok".to_string()), value])
}

fn err(code: &str) -> Value {
    Value::List(vec![
        Value::Symbol("err".to_string()),
        Value::Symbol(code.to_string()),
    ])
}

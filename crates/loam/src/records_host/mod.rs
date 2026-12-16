//! Host adapter for `soil:records`.
//!
//! This exposes one `fungos-records` book as one `soil:records` collection.
//! CRUD, scan, materialized changes, and revision/origin `apply` are local
//! operations; peer transport remains the native `records.sync.*` provider.

use std::sync::Mutex;

use anyhow::Context;
use fungos_records::{Contact, Record, Store};
use rusqlite::{params_from_iter, types::Value as SqlValue};
use wasmtime::component::{HasSelf, Linker};

mod namespaced;
mod query;
pub use namespaced::{Namespace, NamespacedRecordsHost};
pub use query::{aggregate, query};

wasmtime::component::bindgen!({ path: "../../wit/soil-records.wit", world: "records-host" });

pub use self::soil::records::records;

/// Map a store failure to the interface's `io` error, saying why on the host's
/// own stderr first.
///
/// `soil:records` has no "other error" variant, so the cause cannot cross the
/// boundary — but dropping it entirely means a contended store reaches the
/// guest as a bare `io` and the guest can only abort. The engine that knows what
/// went wrong writes it down.
fn store_error(context: &str, error: anyhow::Error) -> records::Error {
    eprintln!("records host: {context}: {error:#}");
    records::Error::Io
}

/// Records one `scan` call may return.
///
/// Reading a 6,000-record book crossed this boundary 12 times at 512 and twice
/// at 4096, and wall-clock did not move: the cost is copying every body into the
/// component, not the call. So this is a memory knob more than a speed one, and
/// it is set high enough that a whole book is two or three crossings without
/// holding an unbounded page at once. The real lever is not fetching bodies a
/// query does not need — see the records-backend follow-ups.
const MAX_PAGE: u32 = 4096;
const CONTACT_SCHEMA: &str = "fungos.contacts/contact";

#[derive(Clone, Debug, PartialEq, Eq)]
enum SchemaPolicy {
    /// Accept any schema, but keep the built-in typed checks for schemas this
    /// host knows. This is the historical default.
    Any,
    /// Accept any schema whose body is a JSON object. The caller owns the
    /// schema-specific shape; this is for a Spore that writes its own records.
    Json,
    Exact(String),
    Contact,
}

pub struct RecordsBookHost {
    store: Mutex<Store>,
    book: String,
    collection: String,
    schema: SchemaPolicy,
}

impl RecordsBookHost {
    /// Accept any non-empty schema in this collection.
    ///
    /// A known typed schema still gets its built-in validator. A caller that
    /// owns the body shape and needs only a JSON object must ask for
    /// [`Self::open_json`] explicitly; a schema string alone is not permission
    /// to skip the typed contract.
    pub fn open(
        root: impl AsRef<std::path::Path>,
        book: impl Into<String>,
        collection: impl Into<String>,
    ) -> anyhow::Result<Self> {
        Self::open_with_policy(root, book, collection, SchemaPolicy::Any)
    }

    /// Accept any schema whose body is a JSON object.
    ///
    /// This is not a typed contact host. Use [`Self::open_contacts`] when the
    /// host is the authority for vCard shape; use this only for a Spore whose
    /// own entrypoint defines the record body.
    pub fn open_json(
        root: impl AsRef<std::path::Path>,
        book: impl Into<String>,
        collection: impl Into<String>,
    ) -> anyhow::Result<Self> {
        Self::open_with_policy(root, book, collection, SchemaPolicy::Json)
    }

    /// Require every entry to carry this schema id.
    pub fn open_with_schema(
        root: impl AsRef<std::path::Path>,
        book: impl Into<String>,
        collection: impl Into<String>,
        schema: impl Into<String>,
    ) -> anyhow::Result<Self> {
        Self::open_with_policy(root, book, collection, SchemaPolicy::Exact(schema.into()))
    }

    /// Contact-specific host: schema `fungos.contacts/contact` and vCard-shaped
    /// body validation.
    pub fn open_contacts(
        root: impl AsRef<std::path::Path>,
        book: impl Into<String>,
        collection: impl Into<String>,
    ) -> anyhow::Result<Self> {
        Self::open_with_policy(root, book, collection, SchemaPolicy::Contact)
    }

    fn open_with_policy(
        root: impl AsRef<std::path::Path>,
        book: impl Into<String>,
        collection: impl Into<String>,
        schema: SchemaPolicy,
    ) -> anyhow::Result<Self> {
        let root = root.as_ref();
        let device = root.join("device_id");
        let store = Store::open(root, &device).context("open fungos-records")?;
        Ok(Self {
            store: Mutex::new(store),
            book: book.into(),
            collection: collection.into(),
            schema,
        })
    }

    pub fn book_id(&self) -> &str {
        &self.book
    }

    pub fn collection_name(&self) -> &str {
        &self.collection
    }

    /// Scan one page through the same `soil:records` path used by a Spore.
    pub fn scan_entries(
        &mut self,
        cursor: Option<&str>,
        limit: u32,
    ) -> anyhow::Result<(Vec<records::Entry>, Option<String>)> {
        let page = <Self as records::Host>::scan(
            self,
            self.collection.clone(),
            cursor.map(str::to_owned),
            limit,
        )
        .map_err(host_error)?;
        Ok((page.entries, page.next))
    }

    /// Read one entry through the same `soil:records` path used by a Spore.
    pub fn get_entry(&mut self, id: &str) -> anyhow::Result<Option<records::Entry>> {
        let key = records::Key {
            collection: self.collection.clone(),
            id: id.to_owned(),
        };
        match <Self as records::Host>::get(self, key) {
            Ok(entry) => Ok(Some(entry)),
            Err(records::Error::NotFound) => Ok(None),
            Err(error) => Err(host_error(error)),
        }
    }

    /// Scan every live entry, bounded so a bad cursor cannot spin forever.
    pub fn scan_all(&mut self, max: usize) -> anyhow::Result<Vec<records::Entry>> {
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let (page, next) = self.scan_entries(cursor.as_deref(), MAX_PAGE)?;
            entries.extend(page);
            if entries.len() >= max {
                entries.truncate(max);
                break;
            }
            match next {
                Some(next) if Some(next.as_str()) != cursor.as_deref() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(entries)
    }

    fn schema_name(&self) -> Option<&str> {
        match &self.schema {
            SchemaPolicy::Any | SchemaPolicy::Json => None,
            SchemaPolicy::Exact(schema) => Some(schema),
            SchemaPolicy::Contact => Some(CONTACT_SCHEMA),
        }
    }

    fn check_schema(&self, schema: &str) -> Result<(), records::Error> {
        if schema.is_empty() {
            return Err(records::Error::Invalid);
        }
        if let Some(expected) = self.schema_name()
            && schema != expected
        {
            return Err(records::Error::Invalid);
        }
        Ok(())
    }

    fn validate_body(
        &self,
        schema: &str,
        body: &[u8],
    ) -> Result<serde_json::Value, records::Error> {
        if body.is_empty() {
            return Err(records::Error::Invalid);
        }
        let value: serde_json::Value =
            serde_json::from_slice(body).map_err(|_| records::Error::Invalid)?;
        if !value.is_object() {
            return Err(records::Error::Invalid);
        }
        if self.schema == SchemaPolicy::Contact
            || (self.schema == SchemaPolicy::Any && schema == CONTACT_SCHEMA)
        {
            let _: Contact =
                serde_json::from_value(value.clone()).map_err(|_| records::Error::Invalid)?;
        }
        Ok(value)
    }

    fn whole_book(&self) -> bool {
        self.collection == "*"
    }

    fn key(&self, key: &records::Key) -> Result<String, records::Error> {
        if key.id.is_empty() {
            return Err(records::Error::Invalid);
        }
        if self.whole_book() {
            // Whole-book binding: the guest collection scopes entity ids the
            // same way the native Theseus Soil host does. This lets one Spore
            // read several collections (director lanes, sprint state, ...)
            // without exposing host paths or opening a second store.
            if key.collection.is_empty() {
                return Ok(key.id.clone());
            }
            return Ok(format!("{}:{}", key.collection, key.id));
        }
        if key.collection != self.collection {
            return Err(records::Error::Invalid);
        }
        Ok(key.id.clone())
    }

    fn entry_for(&self, collection: &str, record: Record) -> records::Entry {
        let body = serde_json::to_vec(&record.fields).unwrap_or_default();
        let id = if self.whole_book() && !collection.is_empty() {
            record
                .entity_id
                .strip_prefix(&format!("{collection}:"))
                .unwrap_or(&record.entity_id)
                .to_string()
        } else {
            record.entity_id.clone()
        };
        records::Entry {
            key: records::Key {
                collection: if self.whole_book() {
                    collection.to_string()
                } else {
                    self.collection.clone()
                },
                id,
            },
            schema: record.schema_id,
            revision: record.updated_hlc,
            updated_at_ms: record.updated_hlc,
            origin: record.origin,
            deleted: record.deleted,
            body,
        }
    }

    fn entry(&self, record: Record) -> records::Entry {
        let collection = if self.whole_book() {
            String::new()
        } else {
            self.collection.clone()
        };
        self.entry_for(&collection, record)
    }
}

fn sql_value(value: &str) -> SqlValue {
    if let Ok(value) = value.parse::<i64>() {
        SqlValue::Integer(value)
    } else if let Ok(value) = value.parse::<f64>() {
        SqlValue::Real(value)
    } else {
        SqlValue::Text(value.to_string())
    }
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

impl RecordsBookHost {
    /// Run one `query` spec in SQL instead of scanning the book and filtering in
    /// Rust. A per-project query is the difference between reading a few rows
    /// and copying the entire book through the component once per project.
    fn query_sql(&mut self, spec: &records::QuerySpec) -> Result<records::Page, records::Error> {
        if spec.collection != self.collection {
            return Err(records::Error::Invalid);
        }
        if spec.limit == 0 || spec.limit > MAX_PAGE {
            return Err(records::Error::OverBudget);
        }
        let mut sql = String::from(
            "SELECT book_id,entity_id,schema_id,schema_version,revision,fields,updated_hlc,deleted,origin \
             FROM records WHERE book_id=? AND deleted=0",
        );
        let mut values = vec![SqlValue::Text(self.book.clone())];
        let prefix = spec.prefix.as_deref().unwrap_or_default();
        if !prefix.is_empty() {
            sql.push_str(" AND entity_id LIKE ? ESCAPE '\\'");
            values.push(SqlValue::Text(format!("{}%", escape_like(prefix))));
        }
        if let Some(cursor) = spec.cursor.as_deref() {
            sql.push_str(" AND entity_id > ?");
            values.push(SqlValue::Text(cursor.to_string()));
        }
        for filter in &spec.filters {
            let path = format!("$.\"{}\"", filter.field.replace('"', "\\\""));
            let value = filter.value.clone().unwrap_or_default();
            match filter.op {
                records::FilterOp::Exists => {
                    sql.push_str(" AND json_extract(fields, ?) IS NOT NULL");
                    values.push(SqlValue::Text(path));
                }
                records::FilterOp::Eq => {
                    sql.push_str(" AND json_extract(fields, ?) = ?");
                    values.push(SqlValue::Text(path));
                    values.push(sql_value(&value));
                }
                records::FilterOp::Prefix => {
                    sql.push_str(" AND CAST(json_extract(fields, ?) AS TEXT) LIKE ? ESCAPE '\\'");
                    values.push(SqlValue::Text(path));
                    values.push(SqlValue::Text(format!("{}%", escape_like(&value))));
                }
                records::FilterOp::Contains => {
                    sql.push_str(" AND CAST(json_extract(fields, ?) AS TEXT) LIKE ? ESCAPE '\\'");
                    values.push(SqlValue::Text(path));
                    values.push(SqlValue::Text(format!("%{}%", escape_like(&value))));
                }
                records::FilterOp::Lt => {
                    sql.push_str(" AND json_extract(fields, ?) < ?");
                    values.push(SqlValue::Text(path));
                    values.push(sql_value(&value));
                }
                records::FilterOp::Lte => {
                    sql.push_str(" AND json_extract(fields, ?) <= ?");
                    values.push(SqlValue::Text(path));
                    values.push(sql_value(&value));
                }
                records::FilterOp::Gt => {
                    sql.push_str(" AND json_extract(fields, ?) > ?");
                    values.push(SqlValue::Text(path));
                    values.push(sql_value(&value));
                }
                records::FilterOp::Gte => {
                    sql.push_str(" AND json_extract(fields, ?) >= ?");
                    values.push(SqlValue::Text(path));
                    values.push(sql_value(&value));
                }
            }
        }
        sql.push_str(" ORDER BY entity_id LIMIT ?");
        values.push(SqlValue::Integer(spec.limit as i64 + 1));

        let mut records = {
            let store = self.store.lock().expect("records store poisoned");
            let mut statement = store
                .db
                .prepare(&sql)
                .map_err(|error| store_error("records query", anyhow::Error::new(error)))?;
            let rows = statement
                .query_map(params_from_iter(values.iter()), |row| {
                    let fields: String = row.get(5)?;
                    Ok(Record {
                        book_id: row.get(0)?,
                        entity_id: row.get(1)?,
                        schema_id: row.get(2)?,
                        schema_version: row.get(3)?,
                        revision: row.get(4)?,
                        fields: serde_json::from_str(&fields).map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                5,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?,
                        updated_hlc: row.get::<_, i64>(6)? as u64,
                        deleted: row.get::<_, i64>(7)? != 0,
                        origin: row.get(8)?,
                    })
                })
                .map_err(|error| store_error("records query", anyhow::Error::new(error)))?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| store_error("records query", anyhow::Error::new(error)))?
        };
        let next = if records.len() > spec.limit as usize {
            records.truncate(spec.limit as usize);
            records.last().map(|record| record.entity_id.clone())
        } else {
            None
        };
        let entries: Vec<records::Entry> = records
            .into_iter()
            .map(|mut record| {
                if !spec.fields.is_empty()
                    && let Some(object) = record.fields.as_object()
                {
                    let mut projected = serde_json::Map::new();
                    for field in &spec.fields {
                        if let Some(value) = object.get(field) {
                            projected.insert(field.clone(), value.clone());
                        }
                    }
                    record.fields = serde_json::Value::Object(projected);
                }
                self.entry(record)
            })
            .collect();
        Ok(records::Page { entries, next })
    }
}

impl records::Host for RecordsBookHost {
    fn get(&mut self, key: records::Key) -> Result<records::Entry, records::Error> {
        let id = self.key(&key)?;
        let record = {
            let store = self.store.lock().expect("records store poisoned");
            store
                .get(&self.book, &id)
                .map_err(|_| records::Error::NotFound)?
        };
        Ok(self.entry_for(&key.collection, record))
    }

    fn scan(
        &mut self,
        collection: String,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<records::Page, records::Error> {
        if !self.whole_book() && collection != self.collection {
            return Err(records::Error::Invalid);
        }
        if limit == 0 || limit > MAX_PAGE {
            return Err(records::Error::OverBudget);
        }
        if self.whole_book() {
            let prefix = if collection.is_empty() {
                String::new()
            } else {
                format!("{collection}:")
            };
            let seek = match (&cursor, collection.is_empty()) {
                (Some(cursor), false) => Some(format!("{prefix}{cursor}")),
                (Some(cursor), true) => Some(cursor.clone()),
                (None, false) => Some(prefix.clone()),
                (None, true) => None,
            };
            let records = {
                let store = self.store.lock().expect("records store poisoned");
                store
                    .scan_records(&self.book, seek.as_deref(), limit as usize + 2)
                    .map_err(|error| store_error("records store", error))?
            };
            let mut entries: Vec<Record> = Vec::new();
            let mut next = None;
            for record in records {
                if !collection.is_empty() && !record.entity_id.starts_with(&prefix) {
                    break;
                }
                if entries.len() == limit as usize {
                    next = Some(
                        record
                            .entity_id
                            .strip_prefix(&prefix)
                            .unwrap_or(&record.entity_id)
                            .to_string(),
                    );
                    break;
                }
                entries.push(record);
            }
            let page = entries
                .into_iter()
                .map(|record| self.entry_for(&collection, record))
                .collect();
            return Ok(records::Page { entries: page, next });
        }
        let records = {
            let store = self.store.lock().expect("records store poisoned");
            store
                .scan_records(&self.book, cursor.as_deref(), limit as usize + 1)
                .map_err(|error| store_error("records store", error))?
        };
        let mut entries: Vec<_> = records.into_iter().collect();
        let next = if entries.len() > limit as usize {
            entries.truncate(limit as usize);
            entries.last().map(|record| record.entity_id.clone())
        } else {
            None
        };
        let page = entries
            .into_iter()
            .map(|record| self.entry(record))
            .collect();
        Ok(records::Page {
            entries: page,
            next,
        })
    }

    fn query(&mut self, spec: records::QuerySpec) -> Result<records::Page, records::Error> {
        self.query_sql(&spec)
    }

    fn aggregate(
        &mut self,
        collection: String,
        spec: records::AggregateSpec,
    ) -> Result<Vec<records::AggregateGroup>, records::Error> {
        crate::records_host::aggregate(self, collection, spec)
    }

    fn scan_packed(
        &mut self,
        collection: String,
        cursor: Option<String>,
        limit: u32,
    ) -> Result<records::PackedPage, records::Error> {
        if collection != self.collection {
            return Err(records::Error::Invalid);
        }
        if limit == 0 || limit > MAX_PAGE {
            return Err(records::Error::OverBudget);
        }
        let records = {
            let store = self.store.lock().expect("records store poisoned");
            store
                .scan_records(&self.book, cursor.as_deref(), limit as usize + 1)
                .map_err(|error| store_error("records store", error))?
        };
        let mut records: Vec<_> = records.into_iter().collect();
        let next = if records.len() > limit as usize {
            records.truncate(limit as usize);
            records.last().map(|record| record.entity_id.clone())
        } else {
            None
        };
        let mut entries = Vec::new();
        for record in records {
            let body = serde_json::to_vec(&record.fields).unwrap_or_default();
            put_u32(&mut entries, record.entity_id.len());
            entries.extend_from_slice(record.entity_id.as_bytes());
            entries.extend_from_slice(&record.updated_hlc.to_le_bytes());
            put_u32(&mut entries, body.len());
            entries.extend_from_slice(&body);
        }
        Ok(records::PackedPage { entries, next })
    }

    fn upsert(&mut self, entry: records::Entry) -> Result<records::Entry, records::Error> {
        let id = self.key(&entry.key)?;
        self.check_schema(&entry.schema)?;
        let body = self.validate_body(&entry.schema, &entry.body)?;
        let mut store = self.store.lock().expect("records store poisoned");
        store
            .put_record(&self.book, &id, &entry.schema, 1, body)
            .map_err(|error| store_error(&format!("upsert {id}"), error))?;
        let record = store
            .get(&self.book, &id)
            .map_err(|error| store_error(&format!("read back {id}"), error))?;
        drop(store);
        Ok(self.entry_for(&entry.key.collection, record))
    }

    fn compare_and_swap(
        &mut self,
        key: records::Key,
        expected: Option<records::Version>,
        entry: records::Entry,
    ) -> Result<records::CasResult, records::Error> {
        let id = self.key(&key)?;
        if entry.key.collection != key.collection || entry.key.id != key.id {
            return Err(records::Error::Invalid);
        }
        if !entry.deleted {
            self.check_schema(&entry.schema)?;
            self.validate_body(&entry.schema, &entry.body)?;
        }

        let mut store = self.store.lock().expect("records store poisoned");
        let current = store.get(&self.book, &id).ok();
        let current_entry = current.as_ref().map(|record| self.entry_for(&key.collection, record.clone()));
        let matches = match (&expected, &current) {
            (None, None) => true,
            // A tombstone is absent for create-if-absent semantics.
            (None, Some(record)) => record.deleted,
            (Some(_), None) => return Err(records::Error::NotFound),
            (Some(version), Some(record)) => {
                record.updated_hlc == version.revision && record.origin == version.origin
            }
        };

        if !matches {
            return Ok(records::CasResult {
                applied: false,
                entry: current_entry.expect("conflict has a current entry"),
            });
        }

        let schema = if entry.schema.is_empty() {
            current
                .as_ref()
                .map(|record| record.schema_id.clone())
                .or_else(|| self.schema_name().map(str::to_owned))
                .ok_or(records::Error::Invalid)?
        } else {
            entry.schema.clone()
        };

        if entry.deleted {
            store
                .delete_record(&self.book, &id, &schema, 1)
                .map_err(|error| store_error("records store", error))?;
        } else {
            let body = self.validate_body(&schema, &entry.body)?;
            store
                .put_record(&self.book, &id, &schema, 1, body)
                .map_err(|error| store_error("records store", error))?;
        }

        let record = store
            .get(&self.book, &id)
            .map_err(|error| store_error("records store", error))?;
        drop(store);
        Ok(records::CasResult {
            applied: true,
            entry: self.entry_for(&key.collection, record),
        })
    }

    fn delete(&mut self, key: records::Key) -> Result<(), records::Error> {
        let id = self.key(&key)?;
        let mut store = self.store.lock().expect("records store poisoned");
        let schema = store
            .get(&self.book, &id)
            .map(|record| record.schema_id)
            .unwrap_or_else(|_| self.schema_name().unwrap_or("unknown/record").to_string());
        store
            .delete_record(&self.book, &id, &schema, 1)
            .map_err(|error| store_error("records store", error))?;
        Ok(())
    }

    fn changes(
        &mut self,
        since: Option<String>,
        limit: u32,
    ) -> Result<records::Page, records::Error> {
        if limit == 0 || limit > MAX_PAGE {
            return Err(records::Error::OverBudget);
        }
        let records = {
            let store = self.store.lock().expect("records store poisoned");
            store
                .scan_changes(&self.book, since.as_deref(), limit as usize + 1)
                .map_err(|_| records::Error::Invalid)?
        };
        let mut entries: Vec<_> = records.into_iter().collect();
        let next = if entries.len() > limit as usize {
            entries.truncate(limit as usize);
            entries
                .last()
                .map(|record| format!("{}:{}", record.updated_hlc, record.entity_id))
        } else {
            None
        };
        let entries = entries
            .into_iter()
            .map(|record| self.entry(record))
            .collect();
        Ok(records::Page { entries, next })
    }

    fn apply(
        &mut self,
        entries: Vec<records::Entry>,
    ) -> Result<records::ApplyResult, records::Error> {
        let mut result = records::ApplyResult {
            applied: 0,
            skipped: 0,
        };
        let mut store = self.store.lock().expect("records store poisoned");
        for entry in entries {
            let id = self.key(&entry.key)?;
            self.check_schema(&entry.schema)?;
            let fields = if entry.deleted {
                serde_json::json!({})
            } else {
                self.validate_body(&entry.schema, &entry.body)?
            };
            let applied = store
                .apply_entry(
                    &self.book,
                    fungos_records::RecordEntry {
                        entity_id: &id,
                        schema_id: &entry.schema,
                        schema_version: 1,
                        fields,
                        deleted: entry.deleted,
                        revision: entry.revision,
                        origin: &entry.origin,
                    },
                )
                .map_err(|error| store_error("records store", error))?;
            if applied {
                result.applied += 1;
            } else {
                result.skipped += 1;
            }
        }
        Ok(result)
    }
}

fn host_error(error: records::Error) -> anyhow::Error {
    anyhow::anyhow!("soil:records {error:?}")
}

pub fn add_to_linker<T>(linker: &mut Linker<T>) -> anyhow::Result<()>
where
    T: records::Host + 'static,
{
    records::add_to_linker::<T, HasSelf<T>>(linker, |state| state)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use self::soil::records::records::Host as _;
    use super::*;

    #[test]
    fn packed_page_frames_id_revision_and_body() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = RecordsBookHost::open(dir.path(), "personal/test/packed", "things").unwrap();
        host.upsert(records::Entry {
            key: records::Key {
                collection: "things".into(),
                id: "one".into(),
            },
            schema: "things/thing".into(),
            revision: 0,
            updated_at_ms: 0,
            origin: String::new(),
            deleted: false,
            body: br#"{"n":1}"#.to_vec(),
        })
        .unwrap();
        let page = host.scan_packed("things".into(), None, 10).unwrap();
        let mut rest = &page.entries[..];
        let id_len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        rest = &rest[4..];
        assert_eq!(&rest[..id_len], b"one");
        rest = &rest[id_len..];
        let revision = u64::from_le_bytes(rest[..8].try_into().unwrap());
        rest = &rest[8..];
        let body_len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        rest = &rest[4..];
        assert_eq!(&rest[..body_len], br#"{"n":1}"#);
        assert!(revision > 0);
        assert!(page.next.is_none());
    }

    fn contact(id: &str) -> records::Entry {
        let value = serde_json::json!({
            "display_name": "Ada Lovelace",
            "given_name": "Ada",
            "family_name": "Lovelace",
            "organization": "",
            "title": "",
            "emails": [{"label": "work", "value": "ada@example.invalid"}],
            "phones": [],
            "addresses": [],
            "urls": [],
            "note": "",
            "birthday": "",
            "uid": id,
            "created": "",
            "last_modified": "",
            "raw_vcard": ""
        });
        records::Entry {
            key: records::Key {
                collection: "contact".into(),
                id: id.into(),
            },
            schema: CONTACT_SCHEMA.into(),
            revision: 0,
            updated_at_ms: 0,
            origin: String::new(),
            deleted: false,
            body: serde_json::to_vec(&value).unwrap(),
        }
    }

    #[test]
    fn generic_collection_accepts_any_schema() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = RecordsBookHost::open(dir.path(), "personal/test/mail", "message").unwrap();
        let entry = records::Entry {
            key: records::Key {
                collection: "message".into(),
                id: "msg-1".into(),
            },
            schema: "fungos.mail/message@1".into(),
            revision: 0,
            updated_at_ms: 0,
            origin: String::new(),
            deleted: false,
            body: serde_json::to_vec(&serde_json::json!({"subject": "hello"})).unwrap(),
        };
        let stored = host.upsert(entry).unwrap();
        assert_eq!(stored.schema, "fungos.mail/message@1");
        assert_eq!(
            host.get(records::Key {
                collection: "message".into(),
                id: "msg-1".into(),
            })
            .unwrap()
            .key
            .id,
            "msg-1"
        );
    }

    #[test]
    fn compare_and_swap_rejects_a_stale_writer_and_allows_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut host =
            RecordsBookHost::open_contacts(dir.path(), "personal/test/contacts", "contact")
                .unwrap();
        let key = records::Key {
            collection: "contact".into(),
            id: "ada".into(),
        };
        let first = host
            .compare_and_swap(key.clone(), None, contact("ada"))
            .unwrap();
        assert!(first.applied);
        let version = records::Version {
            revision: first.entry.revision,
            origin: first.entry.origin.clone(),
        };

        let duplicate = host
            .compare_and_swap(key.clone(), None, contact("ada"))
            .unwrap();
        assert!(!duplicate.applied);
        assert_eq!(duplicate.entry.revision, version.revision);
        assert_eq!(duplicate.entry.origin, version.origin);

        let stale = host
            .compare_and_swap(
                key.clone(),
                Some(records::Version {
                    revision: version.revision.saturating_sub(1),
                    origin: version.origin.clone(),
                }),
                contact("ada"),
            )
            .unwrap();
        assert!(!stale.applied);

        let mut changed = contact("ada");
        changed.revision = 0;
        let replaced = host
            .compare_and_swap(key.clone(), Some(version), changed)
            .unwrap();
        assert!(replaced.applied);
        assert!(replaced.entry.revision >= stale.entry.revision);

        let current = records::Version {
            revision: replaced.entry.revision,
            origin: replaced.entry.origin.clone(),
        };
        let mut tombstone = contact("ada");
        tombstone.deleted = true;
        tombstone.body.clear();
        let deleted = host
            .compare_and_swap(key.clone(), Some(current), tombstone)
            .unwrap();
        assert!(deleted.applied);
        assert!(deleted.entry.deleted);
        assert!(
            host.scan("contact".into(), None, 10)
                .unwrap()
                .entries
                .is_empty()
        );

        assert_eq!(
            host.compare_and_swap(
                records::Key {
                    collection: "contact".into(),
                    id: "missing".into(),
                },
                Some(records::Version {
                    revision: 1,
                    origin: "x".into(),
                }),
                contact("missing"),
            )
            .unwrap_err(),
            records::Error::NotFound
        );
    }

    #[test]
    fn changes_paginate_tombstones_and_apply_across_hosts() {
        let source_dir = tempfile::tempdir().unwrap();
        let target_dir = tempfile::tempdir().unwrap();
        let mut source =
            RecordsBookHost::open_contacts(source_dir.path(), "personal/test/contacts", "contact")
                .unwrap();
        let mut target =
            RecordsBookHost::open_contacts(target_dir.path(), "personal/test/contacts", "contact")
                .unwrap();
        source.upsert(contact("ada")).unwrap();
        source.upsert(contact("grace")).unwrap();

        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = source.changes(cursor.clone(), 1).unwrap();
            seen.extend(page.entries.iter().map(|entry| entry.key.id.clone()));
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, ["ada", "grace"]);

        let all = source.changes(None, 10).unwrap();
        let applied = target.apply(all.entries).unwrap();
        assert_eq!(applied.applied, 2);
        assert_eq!(applied.skipped, 0);
        assert_eq!(
            target
                .get(records::Key {
                    collection: "contact".into(),
                    id: "ada".into()
                })
                .unwrap()
                .key
                .id,
            "ada"
        );

        source
            .delete(records::Key {
                collection: "contact".into(),
                id: "ada".into(),
            })
            .unwrap();
        let changes = source.changes(None, 10).unwrap();
        assert!(
            changes
                .entries
                .iter()
                .any(|entry| entry.key.id == "ada" && entry.deleted)
        );
        let applied = target.apply(changes.entries).unwrap();
        assert_eq!(applied.applied, 1);
        let page = target.scan("contact".into(), None, 10).unwrap();
        assert_eq!(page.entries.len(), 1);
    }

    #[test]
    fn contact_validation_requires_an_explicit_host_policy() {
        let dir = tempfile::tempdir().unwrap();
        let body = serde_json::json!({
            "display_name": "Ada Lovelace",
            "given_name": "Ada",
            "family_name": "Lovelace",
            "uid": "ct-ada",
        });
        let entry = records::Entry {
            key: records::Key {
                collection: "contacts".into(),
                id: "ada".into(),
            },
            schema: CONTACT_SCHEMA.into(),
            revision: 0,
            updated_at_ms: 0,
            origin: String::new(),
            deleted: false,
            body: serde_json::to_vec(&body).unwrap(),
        };

        let mut default =
            RecordsBookHost::open(dir.path(), "personal/test/contacts", "contacts").unwrap();
        assert!(
            <RecordsBookHost as records::Host>::upsert(&mut default, entry.clone()).is_err(),
            "the default generic host keeps validating known typed schemas"
        );

        let mut json =
            RecordsBookHost::open_json(dir.path(), "personal/test/contacts", "contacts").unwrap();
        assert!(
            <RecordsBookHost as records::Host>::upsert(&mut json, entry.clone()).is_ok(),
            "a Spore-owned body needs an explicit JSON-only opener"
        );

        let mut strict =
            RecordsBookHost::open_contacts(dir.path(), "personal/test/contacts", "contacts")
                .unwrap();
        assert!(
            <RecordsBookHost as records::Host>::upsert(&mut strict, entry).is_err(),
            "open_contacts keeps the strict vCard contract"
        );
    }

    #[test]
    fn upsert_get_scan_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut host =
            RecordsBookHost::open_contacts(dir.path(), "personal/test/contacts", "contact")
                .unwrap();
        let inserted = host.upsert(contact("ada")).unwrap();
        assert_eq!(inserted.revision, inserted.updated_at_ms);
        assert_eq!(
            host.get(records::Key {
                collection: "contact".into(),
                id: "ada".into()
            })
            .unwrap()
            .key
            .id,
            "ada"
        );

        let page = host.scan("contact".into(), None, 10).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert!(page.next.is_none());

        host.delete(records::Key {
            collection: "contact".into(),
            id: "ada".into(),
        })
        .unwrap();
        let page = host.scan("contact".into(), None, 10).unwrap();
        assert!(page.entries.is_empty());
    }

    fn thing(host: &mut RecordsBookHost, id: &str, body: serde_json::Value) {
        host.upsert(records::Entry {
            key: records::Key {
                collection: "things".into(),
                id: id.into(),
            },
            schema: "things/thing".into(),
            revision: 0,
            updated_at_ms: 0,
            origin: String::new(),
            deleted: false,
            body: serde_json::to_vec(&body).unwrap(),
        })
        .unwrap();
    }

    #[test]
    fn query_filters_projects_and_paginates() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = RecordsBookHost::open(dir.path(), "personal/test/things", "things").unwrap();
        thing(
            &mut host,
            "a-1",
            serde_json::json!({"project": "a", "status": "open", "n": 1}),
        );
        thing(
            &mut host,
            "a-2",
            serde_json::json!({"project": "a", "status": "closed", "n": 5}),
        );
        thing(
            &mut host,
            "b-1",
            serde_json::json!({"project": "b", "status": "open", "n": 9}),
        );

        let page = host
            .query(records::QuerySpec {
                collection: "things".into(),
                prefix: Some("a-".into()),
                filters: vec![records::Filter {
                    field: "status".into(),
                    op: records::FilterOp::Eq,
                    value: Some("open".into()),
                }],
                fields: vec!["project".into()],
                cursor: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].key.id, "a-1");
        let body: serde_json::Value = serde_json::from_slice(&page.entries[0].body).unwrap();
        assert_eq!(body, serde_json::json!({"project": "a"}));

        let first = host
            .query(records::QuerySpec {
                collection: "things".into(),
                prefix: Some("a-".into()),
                filters: vec![],
                fields: vec![],
                cursor: None,
                limit: 1,
            })
            .unwrap();
        assert_eq!(first.entries.len(), 1);
        let next = first.next.expect("a full page has a cursor");
        let second = host
            .query(records::QuerySpec {
                collection: "things".into(),
                prefix: Some("a-".into()),
                filters: vec![],
                fields: vec![],
                cursor: Some(next),
                limit: 10,
            })
            .unwrap();
        assert_eq!(second.entries.len(), 1);
        assert_eq!(second.entries[0].key.id, "a-2");

        let page = host
            .query(records::QuerySpec {
                collection: "things".into(),
                prefix: None,
                filters: vec![records::Filter {
                    field: "n".into(),
                    op: records::FilterOp::Gte,
                    value: Some("5".into()),
                }],
                fields: vec![],
                cursor: None,
                limit: 10,
            })
            .unwrap();
        assert_eq!(page.entries.len(), 2);
    }

    #[test]
    fn aggregate_groups_and_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let mut host = RecordsBookHost::open(dir.path(), "personal/test/things", "things").unwrap();
        thing(
            &mut host,
            "a-1",
            serde_json::json!({"status": "open", "created": 10}),
        );
        thing(
            &mut host,
            "a-2",
            serde_json::json!({"status": "open", "created": 11}),
        );
        thing(
            &mut host,
            "a-3",
            serde_json::json!({"status": "closed", "created": 20}),
        );

        let groups = host
            .aggregate(
                "things".into(),
                records::AggregateSpec {
                    collection: "things".into(),
                    prefix: Some("a-".into()),
                    filters: vec![],
                    group_by: vec!["status".into()],
                    bucket_field: Some("created".into()),
                    bucket_seconds: 10,
                },
            )
            .unwrap();
        let groups = groups
            .into_iter()
            .map(|group| (group.values, group.count))
            .collect::<Vec<_>>();
        assert_eq!(
            groups,
            vec![
                (vec!["closed".into(), "20".into()], 1),
                (vec!["open".into(), "10".into()], 2),
            ]
        );
    }
}

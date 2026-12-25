//! Persistent, derived index for `soil:index`.
//!
//! SQLite owns entries, extracted text, FTS5 chunks and an optional vector
//! cache. It is a cache: the VFS namespace and `records` remain the sources of
//! truth. Deleting this database must never lose user data.

use std::{
    collections::BTreeMap,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use fungos_vfs::{FileEntry, Hydration, Vfs};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::vfs_host::soil::index::index;

const MAX_CHUNK_BYTES: usize = 4096;
const MAX_FULL_TEXT_ROWS: usize = 4096;

/// Replaceable retrieval backend. SQLite + FTS5 is the first implementation;
/// a dedicated ANN store can replace it without changing `soil:index`.
pub(crate) trait IndexBackend: Send {
    fn refresh(&mut self, vfs: &mut Vfs) -> anyhow::Result<()>;
    fn state(&self) -> index::IndexState;
    fn browse(
        &self,
        parent: &str,
        order: index::Order,
        offset: u64,
        limit: u32,
    ) -> Result<index::Page, index::Error>;
    fn search(&self, query: &index::Query) -> Result<index::Page, index::Error>;
    fn entry(&self, path: &str) -> Option<&Node>;
    /// Every file entry whose whole-content identity is `content_id`, in path
    /// order. The derived index holds the identity of every entry it has seen,
    /// so this is the one lookup `soil:vfs` cannot answer: it is a question
    /// about bytes, not names.
    fn by_content(&self, content_id: &str) -> Vec<&Node>;
    fn children(&self, parent: &str) -> &[String];
    fn missing_chunks(&self, model: &str, limit: usize) -> anyhow::Result<Vec<(String, String)>>;
    fn put_vector(&mut self, chunk_id: &str, model: &str, vector: &[f32]) -> anyhow::Result<()>;
    fn semantic_search(
        &self,
        model: &str,
        query: &[f32],
        limit: usize,
    ) -> anyhow::Result<Vec<ChunkHit>>;
    /// Lloyd k-means over stored vectors for `model`. `Ok(None)` when no
    /// vectors are stored. Persists centroids/assignments for the current
    /// generation, hence `&mut self`.
    fn cluster(
        &mut self,
        model: &str,
        k: usize,
        seed: u64,
        members_per_cluster: usize,
    ) -> anyhow::Result<Option<index::ClusterPage>>;
    /// Citation label for the desktop (VFS root) this index serves.
    fn set_desktop(&mut self, desktop: Option<String>);
}

/// One chunk-level vector hit with its citation span.
pub(crate) struct ChunkHit {
    pub(crate) path: String,
    pub(crate) chunk_id: String,
    pub(crate) span_start: u64,
    pub(crate) span_end: u64,
    pub(crate) text: String,
    pub(crate) score: f32,
}

#[derive(Clone)]
pub(crate) struct Node {
    pub(crate) entry: FileEntry,
    pub(crate) kind: NodeKind,
    pub(crate) child_count: u64,
    pub(crate) text: String,
    pub(crate) tags: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeKind {
    File,
    Directory,
}

pub(crate) struct SqliteIndex {
    db: Connection,
    nodes: BTreeMap<String, Node>,
    children: BTreeMap<String, Vec<String>>,
    generation: u64,
    rebuilt_at_ms: u64,
    ready: bool,
    source_hash: Option<String>,
    desktop: Option<String>,
}

impl SqliteIndex {
    pub(crate) fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let db =
            Connection::open(path).with_context(|| format!("open index {}", path.display()))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=10000;
             CREATE TABLE IF NOT EXISTS meta(
               key TEXT PRIMARY KEY,
               value TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS entries(
               path TEXT PRIMARY KEY,
               content_id TEXT NOT NULL,
               size INTEGER NOT NULL,
               media_type TEXT NOT NULL,
               version INTEGER NOT NULL,
               hydration TEXT NOT NULL,
               pinned INTEGER NOT NULL,
               updated_at_ms INTEGER NOT NULL,
               kind TEXT NOT NULL,
               child_count INTEGER NOT NULL,
               text TEXT NOT NULL,
               tags TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE IF NOT EXISTS chunks(
               chunk_id TEXT PRIMARY KEY,
               path TEXT NOT NULL,
               content_id TEXT NOT NULL,
               ordinal INTEGER NOT NULL,
               text TEXT NOT NULL,
               span_start INTEGER NOT NULL DEFAULT 0,
               span_end INTEGER NOT NULL DEFAULT 0
             );
             CREATE INDEX IF NOT EXISTS chunks_path ON chunks(path);
             CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
               chunk_id UNINDEXED,
               path UNINDEXED,
               text,
               tokenize='unicode61'
             );
             CREATE TABLE IF NOT EXISTS vectors(
               chunk_id TEXT NOT NULL,
               model TEXT NOT NULL,
               dimension INTEGER NOT NULL,
               vector BLOB NOT NULL,
               norm REAL NOT NULL,
               PRIMARY KEY(chunk_id, model)
             );
             CREATE TABLE IF NOT EXISTS clusters(
               model TEXT NOT NULL,
               k INTEGER NOT NULL,
               seed INTEGER NOT NULL,
               generation INTEGER NOT NULL,
               cluster_id INTEGER NOT NULL,
               centroid BLOB NOT NULL,
               size INTEGER NOT NULL,
               iterations INTEGER NOT NULL,
               PRIMARY KEY(model,k,seed,generation,cluster_id)
             );
             CREATE TABLE IF NOT EXISTS cluster_members(
               model TEXT NOT NULL,
               k INTEGER NOT NULL,
               seed INTEGER NOT NULL,
               generation INTEGER NOT NULL,
               chunk_id TEXT NOT NULL,
               cluster_id INTEGER NOT NULL,
               PRIMARY KEY(model,k,seed,generation,chunk_id)
             );",
        )?;
        // Additive migrations for databases created by older hosts. The
        // index is a derived cache, but vectors are expensive to recompute,
        // so upgrading in place beats forcing a rebuild.
        for (table, column, decl) in [
            ("entries", "tags", "TEXT NOT NULL DEFAULT '[]'"),
            ("chunks", "span_start", "INTEGER NOT NULL DEFAULT 0"),
            ("chunks", "span_end", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            let mut statement = db.prepare(&format!("PRAGMA table_info({table})"))?;
            let columns = statement
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(statement);
            if !columns.iter().any(|name| name == column) {
                db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
            }
        }
        let mut index = Self {
            db,
            nodes: BTreeMap::new(),
            children: BTreeMap::new(),
            generation: 0,
            rebuilt_at_ms: 0,
            ready: false,
            source_hash: None,
            desktop: None,
        };
        index.load()?;
        Ok(index)
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready
    }

    /// Build a hit with citation fields. `chunk` is
    /// `(chunk_id, span_start, span_end)` when the hit is chunk-backed.
    fn hit(
        &self,
        node: &Node,
        score: u32,
        snippet: Option<String>,
        matched_by: Option<index::MatchSource>,
        chunk: Option<(String, u64, u64)>,
    ) -> index::Hit {
        let (chunk_id, span_start, span_end) = match chunk {
            Some((id, start, end)) => (Some(id), Some(start), Some(end)),
            None => (None, None, None),
        };
        index::Hit {
            path: node.entry.path.clone(),
            content_id: Some(node.entry.content_id.to_string()),
            score,
            snippet,
            matched_by,
            chunk_id,
            span_start,
            span_end,
            tags: node.tags.clone(),
            desktop: self.desktop.clone(),
        }
    }

    /// Citation for the chunk containing byte `offset` in `node`'s text.
    fn chunk_citation(&self, node: &Node, offset: usize) -> Option<(String, u64, u64)> {
        let content_id = node.entry.content_id.to_string();
        chunk_ranges(&node.text)
            .into_iter()
            .enumerate()
            .find(|(_, (start, end))| offset >= *start && offset < *end)
            .map(|(ordinal, (start, end))| {
                (
                    chunk_id(&node.entry.path, &content_id, ordinal),
                    start as u64,
                    end as u64,
                )
            })
    }

    fn load(&mut self) -> anyhow::Result<()> {
        self.generation = self
            .meta("generation")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        self.rebuilt_at_ms = self
            .meta("rebuilt_at_ms")?
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        self.ready = self.meta("ready")?.as_deref() == Some("1");
        self.source_hash = self.meta("source_hash")?;

        let mut statement = self.db.prepare(
            "SELECT path,content_id,size,media_type,version,hydration,pinned,updated_at_ms,kind,child_count,text,tags
             FROM entries ORDER BY path",
        )?;
        let rows = statement.query_map([], |row| {
            let path: String = row.get(0)?;
            let kind: String = row.get(8)?;
            Ok((
                path.clone(),
                Node {
                    entry: FileEntry {
                        path,
                        content_id: fungos_vfs::ContentId(row.get(1)?),
                        size: row.get::<_, i64>(2)?.max(0) as u64,
                        media_type: row.get(3)?,
                        version: row.get::<_, i64>(4)?.max(0) as u64,
                        hydration: if row.get::<_, String>(5)? == "placeholder" {
                            Hydration::Placeholder
                        } else {
                            Hydration::Present
                        },
                        pinned: row.get::<_, i64>(6)? != 0,
                        updated_at_ms: row.get(7)?,
                        mode: super::NEW_FILE_MODE,
                    },
                    kind: if kind == "dir" {
                        NodeKind::Directory
                    } else {
                        NodeKind::File
                    },
                    child_count: row.get::<_, i64>(9)?.max(0) as u64,
                    text: row.get(10)?,
                    tags: serde_json::from_str(&row.get::<_, String>(11)?).unwrap_or_default(),
                },
            ))
        })?;
        for row in rows {
            let (path, node) = row?;
            self.nodes.insert(path, node);
        }
        self.children = build_children(&self.nodes);
        Ok(())
    }

    fn meta(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT value FROM meta WHERE key=?1", params![key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    fn set_meta_tx(
        transaction: &rusqlite::Transaction<'_>,
        key: &str,
        value: &str,
    ) -> anyhow::Result<()> {
        transaction.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Persist one vector for a current chunk. Vectors are derived cache data,
    /// never authority and never synced by `records`.
    pub(crate) fn put_vector(
        &mut self,
        chunk_id: &str,
        model: &str,
        vector: &[f32],
    ) -> anyhow::Result<()> {
        let mut bytes = Vec::with_capacity(vector.len() * 4);
        let mut norm = 0.0f32;
        for value in vector {
            norm += value * value;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let norm = norm.sqrt();
        self.db.execute(
            "INSERT INTO vectors(chunk_id,model,dimension,vector,norm) VALUES(?1,?2,?3,?4,?5)
             ON CONFLICT(chunk_id,model) DO UPDATE SET
               dimension=excluded.dimension,
               vector=excluded.vector,
               norm=excluded.norm",
            params![chunk_id, model, vector.len() as i64, bytes, norm as f64],
        )?;
        Ok(())
    }

    /// Brute-force cosine search. This is the v1 baseline; `sqlite-vec`, HNSW
    /// or LanceDB can be added behind [`IndexBackend`] when scale requires it.
    fn vector_search(
        &self,
        model: &str,
        query: &[f32],
        limit: usize,
    ) -> anyhow::Result<Vec<ChunkHit>> {
        let query_norm = query.iter().map(|value| value * value).sum::<f32>().sqrt();
        if query_norm == 0.0 || limit == 0 {
            return Ok(Vec::new());
        }
        let mut statement = self.db.prepare(
            "SELECT chunks.path,chunks.chunk_id,chunks.span_start,chunks.span_end,chunks.text,vectors.dimension,vectors.vector,vectors.norm
             FROM vectors JOIN chunks ON chunks.chunk_id=vectors.chunk_id
             WHERE vectors.model=?1",
        )?;
        let rows = statement.query_map(params![model], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?.max(0) as u64,
                row.get::<_, i64>(3)?.max(0) as u64,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)? as usize,
                row.get::<_, Vec<u8>>(6)?,
                row.get::<_, f64>(7)? as f32,
            ))
        })?;
        let mut hits = Vec::new();
        for row in rows {
            let (path, chunk_id, span_start, span_end, text, dimension, bytes, norm) = row?;
            if dimension != query.len() || bytes.len() != dimension * 4 {
                continue;
            }
            let mut dot = 0.0f32;
            for (index, value) in query.iter().enumerate() {
                let start = index * 4;
                let stored = f32::from_le_bytes([
                    bytes[start],
                    bytes[start + 1],
                    bytes[start + 2],
                    bytes[start + 3],
                ]);
                dot += value * stored;
            }
            if norm > 0.0 {
                hits.push(ChunkHit {
                    path,
                    chunk_id,
                    span_start,
                    span_end,
                    text,
                    score: dot / (query_norm * norm),
                });
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.chunk_id.cmp(&b.chunk_id))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    fn rebuild(
        &mut self,
        vfs: &mut Vfs,
        entries: &[FileEntry],
        directories: &[String],
        source_hash: &str,
    ) -> anyhow::Result<()> {
        let nodes = build_nodes(vfs, entries, directories);
        let generation = self.generation.saturating_add(1);
        let rebuilt_at_ms = now_ms();
        // Acquire the write lock before any delete. A deferred transaction can
        // read, then fail to upgrade while another host is rebuilding; SQLite
        // does not invoke the busy handler for that upgrade in WAL. IMMEDIATE
        // makes the bounded busy timeout apply and keeps publication atomic.
        let transaction = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Incremental refresh: chunk ids are a pure function of
        // (path, content_id, ordinal), so an unchanged chunk keeps its id
        // across generations and its stored vector survives. Only vectors
        // whose chunk disappeared (changed or deleted document) are pruned;
        // `missing_chunks` then re-embeds exactly the new/changed chunks.
        transaction.execute_batch(
            "CREATE TEMP TABLE IF NOT EXISTS keep_chunks(chunk_id TEXT PRIMARY KEY);
             DELETE FROM keep_chunks;",
        )?;
        for node in nodes.values() {
            if node.kind == NodeKind::File && !node.text.is_empty() {
                let content_id = node.entry.content_id.to_string();
                for ordinal in 0..chunk_ranges(&node.text).len() {
                    transaction.execute(
                        "INSERT OR IGNORE INTO keep_chunks(chunk_id) VALUES(?1)",
                        params![chunk_id(&node.entry.path, &content_id, ordinal)],
                    )?;
                }
            }
        }
        transaction.execute(
            "DELETE FROM vectors WHERE chunk_id NOT IN (SELECT chunk_id FROM keep_chunks)",
            [],
        )?;
        // Clusters are computed over a generation's vectors; a new
        // generation invalidates persisted centroids/assignments.
        transaction.execute("DELETE FROM clusters", [])?;
        transaction.execute("DELETE FROM cluster_members", [])?;
        transaction.execute("DELETE FROM chunks_fts", [])?;
        transaction.execute("DELETE FROM chunks", [])?;
        transaction.execute("DELETE FROM entries", [])?;
        for node in nodes.values() {
            transaction.execute(
                "INSERT INTO entries(
                   path,content_id,size,media_type,version,hydration,pinned,updated_at_ms,kind,child_count,text,tags
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    node.entry.path,
                    node.entry.content_id.to_string(),
                    node.entry.size as i64,
                    node.entry.media_type,
                    node.entry.version as i64,
                    if node.entry.hydration == Hydration::Placeholder {
                        "placeholder"
                    } else {
                        "present"
                    },
                    node.entry.pinned as i64,
                    node.entry.updated_at_ms,
                    if node.kind == NodeKind::Directory { "dir" } else { "file" },
                    node.child_count as i64,
                    node.text,
                    serde_json::to_string(&node.tags).unwrap_or_else(|_| "[]".into()),
                ],
            )?;
            if node.kind == NodeKind::File && !node.text.is_empty() {
                let content_id = node.entry.content_id.to_string();
                for (ordinal, (start, end)) in chunk_ranges(&node.text).into_iter().enumerate() {
                    let chunk_id = chunk_id(&node.entry.path, &content_id, ordinal);
                    let text = &node.text[start..end];
                    transaction.execute(
                        "INSERT OR REPLACE INTO chunks(chunk_id,path,content_id,ordinal,text,span_start,span_end)
                         VALUES(?1,?2,?3,?4,?5,?6,?7)",
                        params![
                            chunk_id,
                            node.entry.path,
                            content_id,
                            ordinal as i64,
                            text,
                            start as i64,
                            end as i64
                        ],
                    )?;
                    transaction.execute(
                        "INSERT INTO chunks_fts(chunk_id,path,text) VALUES(?1,?2,?3)",
                        params![chunk_id, node.entry.path, text],
                    )?;
                }
            }
        }
        Self::set_meta_tx(&transaction, "generation", &generation.to_string())?;
        Self::set_meta_tx(&transaction, "rebuilt_at_ms", &rebuilt_at_ms.to_string())?;
        Self::set_meta_tx(&transaction, "ready", "1")?;
        Self::set_meta_tx(&transaction, "source_hash", source_hash)?;
        transaction.commit()?;
        self.nodes = nodes;
        self.children = build_children(&self.nodes);
        self.generation = generation;
        self.rebuilt_at_ms = rebuilt_at_ms;
        self.ready = true;
        self.source_hash = Some(source_hash.to_string());
        Ok(())
    }

    fn memory_search(
        &self,
        query: &index::Query,
        parent: Option<&str>,
    ) -> Result<index::Page, index::Error> {
        let needle = query.text.to_lowercase();
        let mode = query.mode.unwrap_or(index::Mode::Substring);
        let mut hits = Vec::new();
        for node in self.nodes.values() {
            if node.kind == NodeKind::Directory {
                continue;
            }
            if !matches_filters(node, parent, query.media_type_prefix.as_deref()) {
                continue;
            }
            let path = node.entry.path.to_lowercase();
            let text = node.text.to_lowercase();
            let text_offset = text.find(&needle);
            let Some((score, matched_by)) = (match mode {
                index::Mode::Substring | index::Mode::FullText => path
                    .contains(&needle)
                    .then_some((1, index::MatchSource::Path))
                    .or_else(|| text_offset.map(|_| (2, index::MatchSource::Text))),
                index::Mode::Fuzzy => fuzzy_score(&path, &needle)
                    .map(|score| (score, index::MatchSource::Path))
                    .or_else(|| {
                        fuzzy_score(&text, &needle)
                            .map(|score| (score.saturating_add(1000), index::MatchSource::Text))
                    }),
                index::Mode::Regex | index::Mode::Semantic => unreachable!(),
            }) else {
                continue;
            };
            let chunk = match matched_by {
                index::MatchSource::Text => {
                    text_offset.and_then(|offset| self.chunk_citation(node, offset))
                }
                _ => None,
            };
            hits.push(self.hit(
                node,
                score,
                text_snippet(&text, &needle),
                Some(matched_by),
                chunk,
            ));
        }
        hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
        let page: Vec<_> = hits
            .into_iter()
            .skip(start)
            .take(query.limit as usize)
            .collect();
        Ok(index::Page {
            hits: page,
            next: None,
            generation: self.generation,
        })
    }

    fn regex_search(
        &self,
        query: &index::Query,
        parent: Option<&str>,
    ) -> Result<index::Page, index::Error> {
        let pattern = regex::RegexBuilder::new(&query.text)
            .case_insensitive(true)
            .size_limit(1 << 20)
            .build()
            .map_err(|_| index::Error::Invalid)?;
        let mut hits = Vec::new();
        for node in self.nodes.values() {
            if node.kind == NodeKind::Directory
                || !matches_filters(node, parent, query.media_type_prefix.as_deref())
            {
                continue;
            }
            let path_match = pattern.find(&node.entry.path);
            let text_match = pattern.find(&node.text);
            if path_match.is_none() && text_match.is_none() {
                continue;
            }
            let matched_by = if path_match.is_some() {
                index::MatchSource::Path
            } else {
                index::MatchSource::Text
            };
            let snippet = text_match.map(|found| {
                let start = found.start().saturating_sub(40);
                let end = (found.end() + 80).min(node.text.len());
                node.text[start..end].to_string()
            });
            let chunk = text_match
                .as_ref()
                .and_then(|found| self.chunk_citation(node, found.start()));
            hits.push(self.hit(node, 1, snippet, Some(matched_by), chunk));
        }
        hits.sort_by(|a, b| a.path.cmp(&b.path));
        let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
        let page: Vec<_> = hits
            .into_iter()
            .skip(start)
            .take(query.limit as usize)
            .collect();
        Ok(index::Page {
            hits: page,
            next: None,
            generation: self.generation,
        })
    }

    fn full_text_search(
        &self,
        query: &index::Query,
        parent: Option<&str>,
    ) -> Result<index::Page, index::Error> {
        let Some(fts_query) = fts_query(&query.text) else {
            return Err(index::Error::Invalid);
        };
        let needle = query.text.to_lowercase();
        type Best = (f64, Option<String>, Option<(String, u64, u64)>);
        let mut best: BTreeMap<String, Best> = BTreeMap::new();
        let mut statement = self
            .db
            .prepare(
                "SELECT chunks_fts.path,bm25(chunks_fts),snippet(chunks_fts,2,'','','…',16),
                        chunks.chunk_id,chunks.span_start,chunks.span_end
                 FROM chunks_fts JOIN chunks ON chunks.chunk_id=chunks_fts.chunk_id
                 WHERE chunks_fts MATCH ?1
                 ORDER BY bm25(chunks_fts)
                 LIMIT ?2",
            )
            .map_err(|_| index::Error::Io)?;
        let rows = statement
            .query_map(params![fts_query, MAX_FULL_TEXT_ROWS as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, f64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?.max(0) as u64,
                    row.get::<_, i64>(5)?.max(0) as u64,
                ))
            })
            .map_err(|_| index::Error::Io)?;
        for row in rows {
            let (path, rank, snippet, chunk_id, span_start, span_end) =
                row.map_err(|_| index::Error::Io)?;
            let citation = Some((chunk_id, span_start, span_end));
            let Some(node) = self.nodes.get(&path) else {
                continue;
            };
            if !matches_filters(node, parent, query.media_type_prefix.as_deref()) {
                continue;
            }
            best.entry(path)
                .and_modify(|entry| {
                    if rank < entry.0 {
                        *entry = (rank, Some(snippet.clone()), citation.clone());
                    }
                })
                .or_insert((rank, Some(snippet), citation));
        }

        let mut ranked: Vec<_> = best.into_iter().collect();
        ranked.sort_by(|a, b| a.1.0.total_cmp(&b.1.0).then_with(|| a.0.cmp(&b.0)));
        let mut hits: Vec<index::Hit> = ranked
            .into_iter()
            .enumerate()
            .filter_map(|(index, (path, (_, snippet, citation)))| {
                let node = self.nodes.get(&path)?;
                Some(self.hit(
                    node,
                    (MAX_FULL_TEXT_ROWS - index).max(1) as u32,
                    snippet,
                    Some(index::MatchSource::Text),
                    citation,
                ))
            })
            .collect();

        // Spotlight-style recall: an exact path hit should not be buried by
        // body text ranking.
        for node in self.nodes.values() {
            if node.kind == NodeKind::Directory
                || !matches_filters(node, parent, query.media_type_prefix.as_deref())
            {
                continue;
            }
            if node.entry.path.to_lowercase().contains(&needle)
                && let Some(hit) = hits.iter_mut().find(|hit| hit.path == node.entry.path)
            {
                hit.score = MAX_FULL_TEXT_ROWS as u32 + 1;
                hit.matched_by = Some(index::MatchSource::Path);
            } else if node.entry.path.to_lowercase().contains(&needle) {
                hits.push(self.hit(
                    node,
                    MAX_FULL_TEXT_ROWS as u32 + 1,
                    None,
                    Some(index::MatchSource::Path),
                    None,
                ));
            }
        }
        hits.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
        let page: Vec<_> = hits
            .into_iter()
            .skip(start)
            .take(query.limit as usize)
            .collect();
        Ok(index::Page {
            hits: page,
            next: None,
            generation: self.generation,
        })
    }
}

impl IndexBackend for SqliteIndex {
    fn refresh(&mut self, vfs: &mut Vfs) -> anyhow::Result<()> {
        let entries = vfs.list("")?;
        let directories = vfs.directories("")?;
        let source_hash = source_hash(&entries, &directories);
        if self.ready && self.source_hash.as_deref() == Some(&source_hash) {
            return Ok(());
        }
        self.rebuild(vfs, &entries, &directories, &source_hash)
    }

    fn state(&self) -> index::IndexState {
        let count = |table: &str| {
            self.db
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .map(|value| value.max(0) as u64)
                .unwrap_or(0)
        };
        index::IndexState {
            ready: self.ready,
            generation: self.generation,
            entries: self.nodes.len() as u64,
            rebuilt_at_ms: self.rebuilt_at_ms,
            chunks: count("chunks"),
            vectors: count("vectors"),
            // The host fills this in; the indexer does not choose a model.
            embedder: None,
        }
    }

    fn browse(
        &self,
        parent: &str,
        order: index::Order,
        offset: u64,
        limit: u32,
    ) -> Result<index::Page, index::Error> {
        if !self.ready {
            return Err(index::Error::NotReady);
        }
        let Some(parent_node) = self.entry(parent) else {
            return Err(index::Error::Invalid);
        };
        if parent_node.kind != NodeKind::Directory {
            return Err(index::Error::Invalid);
        }
        let mut nodes: Vec<_> = self
            .children
            .get(parent)
            .into_iter()
            .flatten()
            .filter_map(|path| self.nodes.get(path))
            .collect();
        match order {
            index::Order::Path => nodes.sort_by(|a, b| a.entry.path.cmp(&b.entry.path)),
            index::Order::PathDesc => nodes.sort_by(|a, b| b.entry.path.cmp(&a.entry.path)),
            index::Order::Modified => {
                nodes.sort_by_key(|node| (node.entry.updated_at_ms, node.entry.path.clone()))
            }
            index::Order::ModifiedDesc => {
                nodes.sort_by_key(|node| (-node.entry.updated_at_ms, node.entry.path.clone()))
            }
            index::Order::Size => {
                nodes.sort_by_key(|node| (node.entry.size, node.entry.path.clone()))
            }
            index::Order::SizeDesc => nodes
                .sort_by_key(|node| (std::cmp::Reverse(node.entry.size), node.entry.path.clone())),
        }
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let total = nodes.len() as u64;
        let hits: Vec<_> = nodes
            .into_iter()
            .skip(start)
            .take(limit as usize)
            .map(|node| self.hit(node, 0, None, None, None))
            .collect();
        let consumed = offset.saturating_add(hits.len() as u64);
        Ok(index::Page {
            hits,
            next: (consumed < total).then_some(consumed),
            generation: self.generation,
        })
    }

    fn search(&self, query: &index::Query) -> Result<index::Page, index::Error> {
        if query.limit == 0 || query.limit > super::MAX_PAGE {
            return Err(index::Error::OverBudget);
        }
        if query.text.trim().is_empty() {
            return Err(index::Error::Invalid);
        }
        let parent = query
            .parent
            .as_deref()
            .map(super::normalize_parent)
            .transpose()
            .map_err(|_| index::Error::Invalid)?;
        if !self.ready {
            return Err(index::Error::NotReady);
        }
        match query.mode.unwrap_or(index::Mode::Substring) {
            index::Mode::Semantic => Err(index::Error::Unsupported),
            index::Mode::FullText => self.full_text_search(query, parent.as_deref()),
            index::Mode::Regex => self.regex_search(query, parent.as_deref()),
            mode => {
                let mut query = query.clone();
                query.mode = Some(mode);
                self.memory_search(&query, parent.as_deref())
            }
        }
    }

    fn entry(&self, path: &str) -> Option<&Node> {
        self.nodes.get(path)
    }

    fn by_content(&self, content_id: &str) -> Vec<&Node> {
        self.nodes
            .values()
            .filter(|node| {
                node.kind == NodeKind::File && node.entry.content_id.0.as_str() == content_id
            })
            .collect()
    }

    fn children(&self, parent: &str) -> &[String] {
        self.children.get(parent).map(Vec::as_slice).unwrap_or(&[])
    }

    fn missing_chunks(&self, model: &str, limit: usize) -> anyhow::Result<Vec<(String, String)>> {
        let mut statement = self.db.prepare(
            "SELECT chunks.chunk_id,chunks.text FROM chunks
             WHERE NOT EXISTS(
               SELECT 1 FROM vectors
               WHERE vectors.chunk_id=chunks.chunk_id AND vectors.model=?1
             )
             ORDER BY chunks.path,chunks.ordinal LIMIT ?2",
        )?;
        let rows = statement.query_map(params![model, limit as i64], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn put_vector(&mut self, chunk_id: &str, model: &str, vector: &[f32]) -> anyhow::Result<()> {
        SqliteIndex::put_vector(self, chunk_id, model, vector)
    }

    fn semantic_search(
        &self,
        model: &str,
        query: &[f32],
        limit: usize,
    ) -> anyhow::Result<Vec<ChunkHit>> {
        self.vector_search(model, query, limit)
    }

    fn set_desktop(&mut self, desktop: Option<String>) {
        self.desktop = desktop;
    }

    fn cluster(
        &mut self,
        model: &str,
        k: usize,
        seed: u64,
        members_per_cluster: usize,
    ) -> anyhow::Result<Option<index::ClusterPage>> {
        // Deterministic input order: chunk_id order, always.
        let mut statement = self.db.prepare(
            "SELECT chunks.chunk_id,chunks.path,chunks.span_start,chunks.span_end,chunks.text,
                    vectors.dimension,vectors.vector,vectors.norm
             FROM vectors JOIN chunks ON chunks.chunk_id=vectors.chunk_id
             WHERE vectors.model=?1 ORDER BY chunks.chunk_id",
        )?;
        let rows = statement.query_map(params![model], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?.max(0) as u64,
                row.get::<_, i64>(3)?.max(0) as u64,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)? as usize,
                row.get::<_, Vec<u8>>(6)?,
                row.get::<_, f64>(7)? as f32,
            ))
        })?;
        let mut items: Vec<(String, String, u64, u64, String)> = Vec::new();
        let mut points: Vec<Vec<f32>> = Vec::new();
        for row in rows {
            let (chunk_id, path, span_start, span_end, text, dimension, bytes, norm) = row?;
            if norm <= 0.0 || bytes.len() != dimension * 4 {
                continue;
            }
            let point = (0..dimension)
                .map(|i| {
                    f32::from_le_bytes([
                        bytes[i * 4],
                        bytes[i * 4 + 1],
                        bytes[i * 4 + 2],
                        bytes[i * 4 + 3],
                    ]) / norm
                })
                .collect();
            items.push((chunk_id, path, span_start, span_end, text));
            points.push(point);
        }
        drop(statement);
        if points.is_empty() || k == 0 || k > points.len() {
            return Ok(None);
        }
        let (centroids, assignments, iterations) = lloyd_kmeans(&points, k, seed);

        // Persist centroids + assignments for this generation so a later
        // reader (or a reopened host) sees the same clustering without
        // recomputing, and so refresh invalidation is explicit.
        let generation = self.generation;
        let transaction = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM clusters WHERE model=?1 AND k=?2 AND seed=?3 AND generation=?4",
            params![model, k as i64, seed as i64, generation as i64],
        )?;
        transaction.execute(
            "DELETE FROM cluster_members WHERE model=?1 AND k=?2 AND seed=?3 AND generation=?4",
            params![model, k as i64, seed as i64, generation as i64],
        )?;
        let mut sizes = vec![0u64; k];
        for assignment in &assignments {
            sizes[*assignment] += 1;
        }
        for (cluster_id, centroid) in centroids.iter().enumerate() {
            let mut bytes = Vec::with_capacity(centroid.len() * 4);
            for value in centroid {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            transaction.execute(
                "INSERT INTO clusters(model,k,seed,generation,cluster_id,centroid,size,iterations)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    model,
                    k as i64,
                    seed as i64,
                    generation as i64,
                    cluster_id as i64,
                    bytes,
                    sizes[cluster_id] as i64,
                    iterations as i64
                ],
            )?;
        }
        for ((chunk_id, ..), assignment) in items.iter().zip(&assignments) {
            transaction.execute(
                "INSERT INTO cluster_members(model,k,seed,generation,chunk_id,cluster_id)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    model,
                    k as i64,
                    seed as i64,
                    generation as i64,
                    chunk_id,
                    *assignment as i64
                ],
            )?;
        }
        transaction.commit()?;

        let clusters = (0..k)
            .map(|cluster_id| {
                let mut members: Vec<(f32, usize)> = assignments
                    .iter()
                    .enumerate()
                    .filter(|(_, assignment)| **assignment == cluster_id)
                    .map(|(i, _)| (cosine(&points[i], &centroids[cluster_id]), i))
                    .collect();
                members.sort_by(|a, b| {
                    b.0.total_cmp(&a.0)
                        .then_with(|| items[a.1].0.cmp(&items[b.1].0))
                });
                let hits = members
                    .into_iter()
                    .take(members_per_cluster)
                    .filter_map(|(score, i)| {
                        let (chunk_id, path, span_start, span_end, text) = &items[i];
                        let node = self.nodes.get(path)?;
                        Some(self.hit(
                            node,
                            (score.max(0.0) * 1_000_000.0) as u32,
                            Some(text.chars().take(160).collect()),
                            Some(index::MatchSource::Embedding),
                            Some((chunk_id.clone(), *span_start, *span_end)),
                        ))
                    })
                    .collect();
                index::ClusterGroup {
                    id: cluster_id as u32,
                    size: sizes[cluster_id],
                    members: hits,
                }
            })
            .collect();
        Ok(Some(index::ClusterPage {
            clusters,
            generation,
            iterations,
        }))
    }
}

fn build_nodes(
    vfs: &mut Vfs,
    entries: &[FileEntry],
    directories: &[String],
) -> BTreeMap<String, Node> {
    let mut nodes = BTreeMap::new();
    nodes.insert(
        String::new(),
        Node {
            entry: FileEntry {
                path: String::new(),
                content_id: fungos_vfs::ContentId(String::new()),
                size: 0,
                media_type: String::new(),
                version: 0,
                hydration: Hydration::Present,
                pinned: false,
                updated_at_ms: 0,
                mode: super::NEW_FILE_MODE,
            },
            kind: NodeKind::Directory,
            child_count: 0,
            text: String::new(),
            tags: Vec::new(),
        },
    );

    for entry in entries {
        let path = entry.path.clone();
        add_ancestors(&mut nodes, &path);
        // No size cap: a large document is chunked whole (4 KiB chunks),
        // so text past 64 KiB is searchable, embeddable and citable.
        let text = if is_indexable_text(entry) && entry.hydration == Hydration::Present {
            vfs.get(&path)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let tags = extract_tags(&text);
        nodes.insert(
            path.clone(),
            Node {
                entry: entry.clone(),
                kind: NodeKind::File,
                child_count: 0,
                text,
                tags,
            },
        );
    }

    for path in directories {
        add_ancestors(&mut nodes, path);
        nodes.entry(path.clone()).or_insert_with(|| Node {
            entry: FileEntry {
                path: path.clone(),
                content_id: fungos_vfs::ContentId(String::new()),
                size: 0,
                media_type: "inode/directory".into(),
                version: 0,
                hydration: Hydration::Present,
                pinned: false,
                updated_at_ms: 0,
                mode: super::NEW_FILE_MODE,
            },
            kind: NodeKind::Directory,
            child_count: 0,
            text: String::new(),
            tags: Vec::new(),
        });
    }

    let paths: Vec<String> = nodes.keys().cloned().collect();
    for path in paths {
        if path.is_empty() {
            continue;
        }
        if let Some((parent, _)) = path.rsplit_once('/') {
            if let Some(node) = nodes.get_mut(parent) {
                node.child_count += 1;
            }
        } else if let Some(root) = nodes.get_mut("") {
            root.child_count += 1;
        }
    }
    nodes
}

fn build_children(nodes: &BTreeMap<String, Node>) -> BTreeMap<String, Vec<String>> {
    let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for path in nodes.keys() {
        if path.is_empty() {
            continue;
        }
        let parent = parent_of(path);
        children.entry(parent).or_default().push(path.clone());
    }
    for values in children.values_mut() {
        values.sort();
    }
    children
}

fn add_ancestors(nodes: &mut BTreeMap<String, Node>, path: &str) {
    let mut prefix = String::new();
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        nodes.entry(prefix.clone()).or_insert_with(|| Node {
            entry: FileEntry {
                path: prefix.clone(),
                content_id: fungos_vfs::ContentId(String::new()),
                size: 0,
                media_type: String::new(),
                version: 0,
                hydration: Hydration::Present,
                pinned: false,
                updated_at_ms: 0,
                mode: super::NEW_FILE_MODE,
            },
            kind: NodeKind::Directory,
            child_count: 0,
            text: String::new(),
            tags: Vec::new(),
        });
    }
}

fn is_indexable_text(entry: &FileEntry) -> bool {
    if entry.media_type.starts_with("text/") {
        return true;
    }
    if [
        "json",
        "javascript",
        "xml",
        "yaml",
        "toml",
        "rust",
        "python",
        "shell",
        "markdown",
        "sql",
        "x-sh",
        "x-rust",
    ]
    .iter()
    .any(|kind| entry.media_type.contains(kind))
    {
        return true;
    }
    let extension = entry
        .path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        extension.as_str(),
        "rs" | "md"
            | "txt"
            | "toml"
            | "yaml"
            | "yml"
            | "json"
            | "js"
            | "mjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "py"
            | "go"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "hpp"
            | "sh"
            | "bash"
            | "zsh"
            | "sql"
            | "html"
            | "css"
            | "lock"
            | "ini"
            | "cfg"
            | "lua"
    )
}

fn source_hash(entries: &[FileEntry], directories: &[String]) -> String {
    let mut hasher = blake3::Hasher::new();
    for path in directories {
        hasher.update(b"dir\0");
        hasher.update(path.as_bytes());
        hasher.update(b"\n");
    }
    for entry in entries {
        hasher.update(entry.path.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.content_id.0.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.media_type.as_bytes());
        hasher.update(b"\0");
        hasher.update(&entry.size.to_le_bytes());
        hasher.update(&entry.version.to_le_bytes());
        hasher.update(&entry.updated_at_ms.to_le_bytes());
        hasher.update(&[matches!(entry.hydration, Hydration::Placeholder) as u8]);
        hasher.update(&[entry.pinned as u8]);
        hasher.update(b"\n");
    }
    hasher.finalize().to_hex().to_string()
}

/// Chunk identity is a pure function of (path, content, ordinal): unchanged
/// chunks keep their id (and vector) across refresh generations, while two
/// paths holding identical bytes still get distinct, citable chunks.
fn chunk_id(path: &str, content_id: &str, ordinal: usize) -> String {
    let path_hash = blake3::hash(path.as_bytes()).to_hex();
    format!("{content_id}:{ordinal}:{}", &path_hash[..16])
}

/// Tags the document itself declares: frontmatter `tags:` (flow or comma
/// list) and inline `#tag` markers. Bounded, lowercased, deduplicated.
/// Never derived from the path — a citation must not invent metadata.
fn extract_tags(text: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    let mut push = |raw: &str, tags: &mut Vec<String>| {
        let tag = raw
            .trim()
            .trim_matches(|c| matches!(c, '[' | ']' | '"' | '\'' | '#'))
            .to_lowercase();
        if tag.len() >= 2
            && tag
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '/'))
            && !tag.chars().all(|c| c.is_ascii_digit())
            && !tags.contains(&tag)
            && tags.len() < 16
        {
            tags.push(tag);
        }
    };
    if let Some(rest) = text.strip_prefix("---") {
        for line in rest.lines().take(64) {
            if line.trim() == "---" {
                break;
            }
            if let Some(value) = line.trim().strip_prefix("tags:") {
                for token in value.split(|c: char| c == ',' || c.is_whitespace()) {
                    push(token, &mut tags);
                }
            }
        }
    }
    let mut previous = ' ';
    for (index, ch) in text.char_indices() {
        if ch == '#' && (previous.is_whitespace() || previous == '(') {
            let word: String = text[index + 1..]
                .chars()
                .take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
                .collect();
            if word.chars().any(|c| c.is_alphabetic()) {
                push(&word, &mut tags);
            }
        }
        previous = ch;
    }
    tags
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// SplitMix64: tiny deterministic PRNG for seeded centroid initialization.
/// Same seed + same points (chunk_id order) => same clusters, always.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Lloyd's algorithm with cosine assignment over unit-normalized points and
/// seeded k-means++ initialization. Bounded at 100 iterations; stops when
/// assignments stabilize. Empty clusters are reseeded to the point farthest
/// from its assigned centroid (deterministic tie-break by index).
fn lloyd_kmeans(points: &[Vec<f32>], k: usize, seed: u64) -> (Vec<Vec<f32>>, Vec<usize>, u32) {
    let n = points.len();
    let dimension = points[0].len();
    let mut rng = SplitMix64(seed);
    // k-means++ seeding.
    let mut centroids: Vec<Vec<f32>> = vec![points[(rng.next() % n as u64) as usize].clone()];
    while centroids.len() < k {
        let weights: Vec<f64> = points
            .iter()
            .map(|point| {
                let nearest = centroids
                    .iter()
                    .map(|centroid| cosine(point, centroid))
                    .fold(f32::MIN, f32::max);
                let distance = (1.0 - nearest).max(0.0) as f64;
                distance * distance
            })
            .collect();
        let total: f64 = weights.iter().sum();
        let pick = if total <= 0.0 {
            (rng.next() % n as u64) as usize
        } else {
            let mut target = (rng.next() % 1_000_000) as f64 / 1_000_000.0 * total;
            let mut chosen = n - 1;
            for (i, weight) in weights.iter().enumerate() {
                target -= weight;
                if target <= 0.0 {
                    chosen = i;
                    break;
                }
            }
            chosen
        };
        centroids.push(points[pick].clone());
    }

    let mut assignments = vec![usize::MAX; n];
    let mut iterations = 0u32;
    for _ in 0..100 {
        iterations += 1;
        let mut changed = false;
        for (i, point) in points.iter().enumerate() {
            let mut best = 0usize;
            let mut best_score = f32::MIN;
            for (cluster_id, centroid) in centroids.iter().enumerate() {
                let score = cosine(point, centroid);
                if score > best_score {
                    best_score = score;
                    best = cluster_id;
                }
            }
            if assignments[i] != best {
                assignments[i] = best;
                changed = true;
            }
        }
        // Recompute centroids as normalized means; reseed empty clusters.
        let mut sums = vec![vec![0.0f32; dimension]; k];
        let mut counts = vec![0usize; k];
        for (point, assignment) in points.iter().zip(&assignments) {
            counts[*assignment] += 1;
            for (sum, value) in sums[*assignment].iter_mut().zip(point) {
                *sum += value;
            }
        }
        for cluster_id in 0..k {
            if counts[cluster_id] == 0 {
                let farthest = (0..n)
                    .min_by(|a, b| {
                        cosine(&points[*a], &centroids[assignments[*a]])
                            .total_cmp(&cosine(&points[*b], &centroids[assignments[*b]]))
                            .then_with(|| a.cmp(b))
                    })
                    .unwrap_or(0);
                centroids[cluster_id] = points[farthest].clone();
                changed = true;
            } else {
                let norm = sums[cluster_id]
                    .iter()
                    .map(|value| value * value)
                    .sum::<f32>()
                    .sqrt();
                if norm > 0.0 {
                    centroids[cluster_id] =
                        sums[cluster_id].iter().map(|value| value / norm).collect();
                }
            }
        }
        if !changed {
            break;
        }
    }
    (centroids, assignments, iterations)
}

fn chunk_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    let mut last = 0usize;
    for (index, ch) in text.char_indices() {
        let end = index + ch.len_utf8();
        if end - start > MAX_CHUNK_BYTES && index > start {
            ranges.push((start, last));
            start = index;
        }
        last = end;
    }
    if start < text.len() {
        ranges.push((start, text.len()));
    }
    ranges
}

fn fts_query(text: &str) -> Option<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    if tokens.is_empty() {
        return None;
    }
    Some(
        tokens
            .into_iter()
            .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

fn matches_filters(node: &Node, parent: Option<&str>, media_type_prefix: Option<&str>) -> bool {
    if let Some(parent) = parent
        && parent_of(&node.entry.path) != parent
    {
        return false;
    }
    if let Some(prefix) = media_type_prefix
        && !node.entry.media_type.starts_with(prefix)
    {
        return false;
    }
    true
}

fn text_snippet(text: &str, needle: &str) -> Option<String> {
    let position = text.find(needle)?;
    let start = position.saturating_sub(40);
    let end = (position + needle.len() + 40).min(text.len());
    Some(text[start..end].to_string())
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<u32> {
    let mut score = 0u32;
    let mut position = 0usize;
    for ch in needle.chars() {
        let offset = haystack[position..].find(ch)?;
        score = score.saturating_add(1 + offset as u32);
        position += offset + ch.len_utf8();
    }
    Some(score)
}

fn parent_of(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(parent, _)| parent.to_string())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_ranges_are_utf8_safe() {
        let text = "a".repeat(MAX_CHUNK_BYTES) + "é";
        let ranges = chunk_ranges(&text);
        assert!(ranges.len() >= 2);
        for (start, end) in ranges {
            assert!(text.is_char_boundary(start));
            assert!(text.is_char_boundary(end));
        }
    }

    #[test]
    fn tags_come_from_the_document_not_the_path() {
        let text = "---\ntags: [Sailing, boat-work]\n---\nbody #harbor and #123 and C#\n";
        assert_eq!(extract_tags(text), vec!["sailing", "boat-work", "harbor"]);
        assert!(extract_tags("plain text, no tags").is_empty());
    }

    #[test]
    fn lloyd_kmeans_is_deterministic_and_separates() {
        let points = vec![
            vec![1.0, 0.0],
            vec![0.99, 0.14],
            vec![0.0, 1.0],
            vec![0.14, 0.99],
        ];
        let (centroids_a, assignments_a, _) = lloyd_kmeans(&points, 2, 42);
        let (centroids_b, assignments_b, _) = lloyd_kmeans(&points, 2, 42);
        assert_eq!(assignments_a, assignments_b);
        assert_eq!(centroids_a, centroids_b);
        assert_eq!(assignments_a[0], assignments_a[1]);
        assert_eq!(assignments_a[2], assignments_a[3]);
        assert_ne!(assignments_a[0], assignments_a[2]);
    }

    #[test]
    fn chunk_ids_are_stable_and_path_scoped() {
        assert_eq!(
            chunk_id("a.txt", "blake3:x", 0),
            chunk_id("a.txt", "blake3:x", 0)
        );
        assert_ne!(
            chunk_id("a.txt", "blake3:x", 0),
            chunk_id("b.txt", "blake3:x", 0)
        );
        assert_ne!(
            chunk_id("a.txt", "blake3:x", 0),
            chunk_id("a.txt", "blake3:y", 0)
        );
    }

    #[test]
    fn fts_queries_are_escaped() {
        assert_eq!(
            fts_query("greece trip"),
            Some("\"greece\" OR \"trip\"".into())
        );
        assert_eq!(fts_query("   "), None);
        assert_eq!(fts_query("a\"b"), Some("\"a\" OR \"b\"".into()));
    }

    #[test]
    fn vectors_round_trip_and_rank_by_cosine() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = SqliteIndex::open(dir.path().join("index.sqlite3")).unwrap();
        index
            .db
            .execute(
                "INSERT INTO chunks(chunk_id,path,content_id,ordinal,text) VALUES
             ('a','a.txt','ca',0,'a'),
             ('b','b.txt','cb',0,'b')",
                [],
            )
            .unwrap();
        index.put_vector("a", "test-model", &[1.0, 0.0]).unwrap();
        index.put_vector("b", "test-model", &[0.0, 1.0]).unwrap();
        let hits = index.vector_search("test-model", &[0.9, 0.1], 2).unwrap();
        assert_eq!(hits[0].path, "a.txt");
        assert_eq!(hits[0].chunk_id, "a");
        assert!(hits[0].score > hits[1].score);
    }
}

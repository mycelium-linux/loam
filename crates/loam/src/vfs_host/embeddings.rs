//! Host-selected embedding providers for `soil:index` semantic search.
//!
//! Local Model2Vec is the bootstrap default. A remote provider can be used
//! only when the host operator supplies an endpoint explicitly; a Spore
//! never chooses a model, endpoint, token, or network route.
//!
//! Production composition (`VfsHost::open_configured`) reads:
//!
//! - `LOAM_INDEX_EMBEDDER`: `model2vec` | `remote` | `none`. Unset means:
//!   Model2Vec when a vendored model directory exists (below), else none.
//! - `LOAM_INDEX_MODEL_PATH`: vendored Model2Vec model directory, loaded
//!   with `from_path` — no network at runtime. Acquire once, out of band:
//!   `hf download minishlab/potion-base-8M --local-dir ~/.local/share/loam/models/potion-base-8M`
//!   (that default path is picked up automatically when present).
//! - `LOAM_INDEX_EMBED_ENDPOINT` / `LOAM_INDEX_EMBED_MODEL` /
//!   `LOAM_INDEX_EMBED_DIM` / `LOAM_INDEX_EMBED_API_KEY`: OpenAI-compatible
//!   remote provider (`remote` feature, in the default profile).
//!
//! A configured provider that fails to load is a typed unavailable:
//! the host stays up, `knn`/`cluster` return `unsupported`, and
//! `index-state.embedder` is none. It never silently falls back to a
//! different model — vectors from two models must not mix.

#[cfg(feature = "model2vec")]
use std::sync::Mutex;

#[cfg(feature = "model2vec")]
use anyhow::Context;
#[cfg(feature = "remote")]
use anyhow::anyhow;

/// One embedding model behind a text-in/vector-out boundary.
pub trait EmbeddingProvider: Send + Sync {
    /// Stable cache key. Change it whenever the model or normalization changes.
    fn model_id(&self) -> &str;
    fn dimension(&self) -> usize;
    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>>;
}

/// Tiny static Model2Vec model. Text-only, fast, and fully local after the
/// first model pull.
#[cfg(feature = "model2vec")]
pub struct Model2VecEmbedder {
    model: Mutex<model2vec_rs::model::StaticModel>,
    model_id: String,
    dimension: usize,
}

#[cfg(feature = "model2vec")]
impl Model2VecEmbedder {
    pub fn potion_base_8m() -> anyhow::Result<Self> {
        Self::from_pretrained("minishlab/potion-base-8M")
    }

    pub fn from_pretrained(repo: &str) -> anyhow::Result<Self> {
        let model = model2vec_rs::model::StaticModel::from_pretrained(repo, None, None, None)
            .with_context(|| format!("load Model2Vec model {repo}"))?;
        let dimension = model.dim();
        Ok(Self {
            model: Mutex::new(model),
            model_id: format!("model2vec:{repo}"),
            dimension,
        })
    }

    pub fn from_path(path: impl AsRef<std::path::Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let model = model2vec_rs::model::StaticModel::from_pretrained(path, None, None, None)
            .with_context(|| format!("load Model2Vec model {}", path.display()))?;
        let dimension = model.dim();
        Ok(Self {
            model: Mutex::new(model),
            model_id: format!("model2vec:{}", path.display()),
            dimension,
        })
    }
}

#[cfg(feature = "model2vec")]
impl EmbeddingProvider for Model2VecEmbedder {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimension(&self) -> usize {
        self.dimension
    }

    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let model = self.model.lock().expect("embedding model poisoned");
        Ok(model.encode_with_args(texts, Some(512), 32))
    }
}

/// Opt-in OpenAI-compatible `/v1/embeddings` client. UMIE or any compatible
/// gateway can sit behind this; the host supplies the URL, model, and token.
#[cfg(feature = "remote")]
pub struct RemoteEmbeddingProvider {
    endpoint: String,
    model: String,
    api_key: Option<String>,
    dimension: usize,
    model_id: String,
}

#[cfg(feature = "remote")]
impl RemoteEmbeddingProvider {
    pub fn new(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: Option<String>,
        dimension: usize,
    ) -> anyhow::Result<Self> {
        let endpoint = endpoint.into();
        let model = model.into();
        if endpoint.is_empty() || model.is_empty() || dimension == 0 {
            return Err(anyhow!(
                "remote embedding endpoint, model, and dimension are required"
            ));
        }
        Ok(Self {
            model_id: format!("remote:{model}"),
            endpoint,
            model,
            api_key,
            dimension,
        })
    }
}

#[cfg(feature = "remote")]
impl EmbeddingProvider for RemoteEmbeddingProvider {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn dimension(&self) -> usize {
        self.dimension
    }

    fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let body = serde_json::json!({
            "model": self.model,
            "input": texts,
        });
        let mut request = ureq::post(&self.endpoint).set("content-type", "application/json");
        if let Some(key) = &self.api_key {
            request = request.set("authorization", &format!("Bearer {key}"));
        }
        let response: serde_json::Value = request
            .send_json(body)
            .with_context(|| format!("embedding request to {}", self.endpoint))?
            .into_json()
            .context("decode embedding response")?;
        let data = response
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow!("embedding response has no data array"))?;
        let mut out = Vec::with_capacity(data.len());
        for item in data {
            let vector = item
                .get("embedding")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| anyhow!("embedding item has no embedding"))?;
            if vector.len() != self.dimension {
                return Err(anyhow!(
                    "embedding dimension {} does not match configured {}",
                    vector.len(),
                    self.dimension
                ));
            }
            out.push(
                vector
                    .iter()
                    .map(|value| value.as_f64().map(|value| value as f32))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| anyhow!("embedding contains a non-number"))?,
            );
        }
        if out.len() != texts.len() {
            return Err(anyhow!(
                "embedding response returned {} vectors for {} inputs",
                out.len(),
                texts.len()
            ));
        }
        Ok(out)
    }
}

#[cfg(all(test, feature = "model2vec"))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "downloads and loads the potion-base-8M model"]
    fn potion_base_8m_produces_a_unit_vector() {
        let embedder = Model2VecEmbedder::potion_base_8m().unwrap();
        assert_eq!(embedder.dimension(), 256);
        let vectors = embedder.embed(&["a greece trip".to_string()]).unwrap();
        assert_eq!(vectors.len(), 1);
        assert_eq!(vectors[0].len(), 256);
        let norm = vectors[0].iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3, "norm {norm}");
    }
}

/// Resolve the host-configured embedding provider from `LOAM_INDEX_*` env.
/// `Ok(None)` = semantic search not configured. `Err(reason)` = configured
/// but unavailable (typed unavailable; caller keeps the host up).
pub fn provider_from_env(
) -> Result<Option<std::sync::Arc<dyn EmbeddingProvider>>, String> {
    let mode = std::env::var("LOAM_INDEX_EMBEDDER").unwrap_or_default();
    let model_path = std::env::var_os("LOAM_INDEX_MODEL_PATH")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let data = std::env::var_os("XDG_DATA_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME")
                        .map(|home| std::path::PathBuf::from(home).join(".local/share"))
                })?;
            let candidate = data.join("loam/models/potion-base-8M");
            candidate.is_dir().then_some(candidate)
        });
    match mode.as_str() {
        "none" | "off" => Ok(None),
        "remote" => remote_from_env().map(Some),
        "model2vec" => model2vec_from(model_path).map(Some),
        "" => match model_path {
            Some(path) => model2vec_from(Some(path)).map(Some),
            None => Ok(None),
        },
        other => Err(format!(
            "LOAM_INDEX_EMBEDDER={other:?} is not model2vec|remote|none"
        )),
    }
}

#[cfg(feature = "model2vec")]
fn model2vec_from(
    path: Option<std::path::PathBuf>,
) -> Result<std::sync::Arc<dyn EmbeddingProvider>, String> {
    let embedder = match path {
        Some(path) => Model2VecEmbedder::from_path(&path)
            .map_err(|error| format!("load vendored Model2Vec {}: {error:#}", path.display()))?,
        // Explicit opt-in with no vendored path: one-time HF pull, then the
        // hf-hub cache serves it locally. Prefer vendoring for fleet hosts.
        None => Model2VecEmbedder::potion_base_8m()
            .map_err(|error| format!("load Model2Vec potion-base-8M: {error:#}"))?,
    };
    Ok(std::sync::Arc::new(embedder))
}

#[cfg(not(feature = "model2vec"))]
fn model2vec_from(
    _path: Option<std::path::PathBuf>,
) -> Result<std::sync::Arc<dyn EmbeddingProvider>, String> {
    Err("this loam was built without the model2vec feature".into())
}

#[cfg(feature = "remote")]
fn remote_from_env() -> Result<std::sync::Arc<dyn EmbeddingProvider>, String> {
    let endpoint = std::env::var("LOAM_INDEX_EMBED_ENDPOINT")
        .map_err(|_| "LOAM_INDEX_EMBED_ENDPOINT is required for remote".to_string())?;
    let model = std::env::var("LOAM_INDEX_EMBED_MODEL")
        .map_err(|_| "LOAM_INDEX_EMBED_MODEL is required for remote".to_string())?;
    let dimension: usize = std::env::var("LOAM_INDEX_EMBED_DIM")
        .map_err(|_| "LOAM_INDEX_EMBED_DIM is required for remote".to_string())?
        .parse()
        .map_err(|_| "LOAM_INDEX_EMBED_DIM must be a positive integer".to_string())?;
    let api_key = std::env::var("LOAM_INDEX_EMBED_API_KEY").ok();
    let provider = RemoteEmbeddingProvider::new(endpoint, model, api_key, dimension)
        .map_err(|error| format!("{error:#}"))?;
    Ok(std::sync::Arc::new(provider))
}

#[cfg(not(feature = "remote"))]
fn remote_from_env() -> Result<std::sync::Arc<dyn EmbeddingProvider>, String> {
    Err("this loam was built without the remote feature".into())
}

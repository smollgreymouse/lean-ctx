// SPDX-License-Identifier: Apache-2.0
//! Tool-embedding store and warm-up (PR-C): the semantic layer for
//! `ctx_tools find`.
//!
//! Store: `{model, dimensions, entries: [{handle, text_hash, quant: int8}]}`
//! at `<data_dir>/gateway/tool_embeddings.json` — one file shared by every
//! lean-ctx process on the host, atomically written (temp + rename), int8
//! codes like the knowledge side-car. A different `model` field invalidates
//! the whole store (one-shot rebuild).
//!
//! Warm-up (plan §5): the first `find` with `semantic = "on"` in the
//! effective profile spawns ONE `std::thread` — the MCP handler creates a
//! per-call Tokio runtime that dies with the call, so the load must live on a
//! detached thread. Steps: load the engine (blocking, possibly seconds),
//! diff the store against the live catalog texts, embed what is missing or
//! changed, save. While not `ready`, `find` answers lexically and the trail
//! says `warming`. A failure is recorded with its reason and retried after a
//! 60 s cooldown — never silently forever (PR-A lesson).
//!
//! `reindex` is the manual full rebuild: it loads the engine blocking in the
//! caller and returns the error text instead of swallowing it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::catalog::CatalogEntry;
use super::search_keys::SearchKeys;
use crate::core::embedding_quant::{self, QuantizedVector};

/// Retry window after a failed warm-up, mirroring the shared-engine cooldown.
const WARM_RETRY_COOLDOWN_SECS: u64 = 60;
/// Hard cap on the embedded text (MiniLM cuts at 256 wordpiece tokens, ~1 KB
/// of English); the description is cut at a word boundary, keys always fit.
const MAX_TEXT_CHARS: usize = 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEmbeddingEntry {
    pub handle: String,
    /// blake3 prefix of the embedded text — a changed text re-embeds.
    pub text_hash: String,
    pub quant: QuantizedVector,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEmbeddingIndex {
    /// Index identity: a model change rebuilds the whole store.
    pub model: String,
    pub dimensions: usize,
    pub entries: Vec<ToolEmbeddingEntry>,
}

impl ToolEmbeddingIndex {
    fn path() -> Option<std::path::PathBuf> {
        crate::core::data_dir::lean_ctx_data_dir()
            .ok()
            .map(|dir| dir.join("gateway").join("tool_embeddings.json"))
    }

    pub fn load() -> Option<Self> {
        let content = std::fs::read_to_string(Self::path()?).ok()?;
        serde_json::from_str(&content).ok()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path().ok_or_else(|| "cannot resolve data directory".to_string())?;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let json = serde_json::to_string(self).map_err(|error| format!("{error}"))?;
        crate::config_io::write_atomic(&path, &json)
    }

    pub fn get(&self, handle: &str) -> Option<&QuantizedVector> {
        self.entries
            .iter()
            .find(|entry| entry.handle == handle)
            .map(|entry| &entry.quant)
    }

    pub fn upsert(&mut self, handle: &str, text_hash: String, quant: QuantizedVector) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.handle == handle) {
            entry.text_hash = text_hash;
            entry.quant = quant;
        } else {
            self.entries.push(ToolEmbeddingEntry {
                handle: handle.to_string(),
                text_hash,
                quant,
            });
        }
    }
}

/// blake3 prefix — stable across processes, unlike the std hasher.
pub fn text_hash(text: &str) -> String {
    let hex = blake3::hash(text.as_bytes()).to_hex();
    hex[..16].to_string()
}

/// The text embedded for one tool: name parts, server, description (cut at a
/// word boundary within `MAX_TEXT_CHARS`), then the keys — they always fit.
pub fn tool_text(entry: &CatalogEntry, keys: &SearchKeys) -> String {
    let mut parts: Vec<String> = super::search_keys::name_parts(&entry.tool);
    parts.push(entry.server.clone());
    let mut text = parts.join(" ");
    text.push('\n');
    let description = entry.description.trim();
    if description.len() > MAX_TEXT_CHARS {
        let cut = description[..MAX_TEXT_CHARS]
            .rsplit_once(' ')
            .map_or(MAX_TEXT_CHARS, |(head, _)| head.len());
        text.push_str(&description[..cut]);
        text.push_str(" …");
    } else {
        text.push_str(description);
    }
    if let Some(handle_keys) = keys.for_handle(&entry.namespaced) {
        let rendered: Vec<String> = handle_keys.iter().map(|key| key.tokens.join(" ")).collect();
        text.push_str("\nkeys: ");
        text.push_str(&rendered.join("; "));
    }
    text
}

/// Current text per handle for the whole catalog.
pub fn catalog_texts(catalog: &[CatalogEntry], keys: &SearchKeys) -> HashMap<String, String> {
    catalog
        .iter()
        .map(|entry| (entry.namespaced.clone(), tool_text(entry, keys)))
        .collect()
}

// --- process-wide warm-up state ---

#[derive(Debug, Clone, PartialEq)]
enum Warm {
    Cold,
    Warming,
    Ready,
    Failed { reason: String, at: Instant },
}

static INDEX_SLOT: OnceLock<Arc<Mutex<Option<Arc<ToolEmbeddingIndex>>>>> = OnceLock::new();
static WARM_STATE: Mutex<Warm> = Mutex::new(Warm::Cold);
static WARM_STARTED: Mutex<bool> = Mutex::new(false);

fn index_slot() -> &'static Arc<Mutex<Option<Arc<ToolEmbeddingIndex>>>> {
    INDEX_SLOT.get_or_init(|| Arc::new(Mutex::new(None)))
}

fn set_warm(state: Warm) {
    if let Ok(mut guard) = WARM_STATE.lock() {
        *guard = state;
    }
}

/// Short state tag for trail mode naming: cold|warming|ready|failed.
pub fn state_tag() -> &'static str {
    match &*WARM_STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        Warm::Cold => "cold",
        Warm::Warming => "warming",
        Warm::Ready => "ready",
        Warm::Failed { .. } => "failed",
    }
}

/// One-line warm-up state for `status` (no silent degradation).
pub fn state_line(semantic_enabled: bool) -> String {
    if !semantic_enabled {
        return "semantic off".to_string();
    }
    #[cfg(not(feature = "embeddings"))]
    {
        return "off (binary built without embeddings feature)".to_string();
    }
    #[cfg(feature = "embeddings")]
    {
        match &*WARM_STATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            Warm::Cold => "cold (warms on first find)".to_string(),
            Warm::Warming => "warming (finds answer lexically meanwhile)".to_string(),
            Warm::Ready => match index_slot()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
            {
                Some(index) => format!(
                    "ready ({} vector(s), model {})",
                    index.entries.len(),
                    index.model
                ),
                None => "ready (no vectors)".to_string(),
            },
            Warm::Failed { reason, at } => {
                let elapsed = at.elapsed().as_secs();
                format!(
                    "failed: {reason} (retry in ~{}s)",
                    WARM_RETRY_COOLDOWN_SECS.saturating_sub(elapsed).max(1)
                )
            }
        }
    }
}

/// Snapshot for the scoring path, if a store is loaded.
pub fn snapshot() -> Option<Arc<ToolEmbeddingIndex>> {
    index_slot()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(Arc::clone))
}

/// Spawn the one-shot warm-up thread when the state allows it (cold, or a
/// failure whose cooldown elapsed). Idempotent: a warming thread is never
/// duplicated.
pub fn ensure_warm(catalog: &[CatalogEntry], keys: &SearchKeys) {
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (catalog, keys);
        return;
    }
    #[cfg(feature = "embeddings")]
    {
        if !crate::core::embeddings::background_load_allowed() {
            // Short-lived processes (unit tests, CLI one-shots) never spawn the
            // detached loader — same guard as the knowledge engine activation.
            return;
        }
        {
            let mut started = WARM_STARTED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let allowed = match &*WARM_STATE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                Warm::Warming | Warm::Ready => false,
                Warm::Failed { at, .. }
                    if at.elapsed() < Duration::from_secs(WARM_RETRY_COOLDOWN_SECS) =>
                {
                    false
                }
                Warm::Cold | Warm::Failed { .. } => true,
            };
            if !allowed || *started {
                return;
            }
            *started = true;
        }
        set_warm(Warm::Warming);
        let catalog: Vec<CatalogEntry> = catalog.to_vec();
        let keys = keys.clone();
        std::thread::spawn(move || match warm_blocking(&catalog, &keys) {
            Ok(index) => {
                *index_slot()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(index));
                set_warm(Warm::Ready);
            }
            Err(reason) => {
                set_warm(Warm::Failed {
                    reason,
                    at: Instant::now(),
                });
                // Allow a later retry after the cooldown.
                *WARM_STARTED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
        });
    }
}

/// Blocking full warm-up used by the thread and by `reindex`. Returns the
/// fresh index; without the embeddings feature the semantic layer is compiled
/// out and the call reports that as an error.
pub fn warm_blocking(
    catalog: &[CatalogEntry],
    keys: &SearchKeys,
) -> Result<ToolEmbeddingIndex, String> {
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (catalog, keys);
        Err("embeddings feature is disabled in this build".to_string())
    }
    #[cfg(feature = "embeddings")]
    {
        let engine = crate::core::embeddings::shared_engine()
            .ok_or_else(|| "embedding engine unavailable".to_string())?;
        let model = crate::core::embeddings::resolved_model_id();
        let dimensions = engine.dimensions();
        let mut index = ToolEmbeddingIndex::load().unwrap_or(ToolEmbeddingIndex {
            model: model.clone(),
            dimensions,
            entries: Vec::new(),
        });
        if index.model != model || index.dimensions != dimensions {
            // Model change → one-shot full rebuild.
            index = ToolEmbeddingIndex {
                model: model.clone(),
                dimensions,
                entries: Vec::new(),
            };
        }
        let mut embedded = 0usize;
        for entry in catalog {
            let text = tool_text(entry, keys);
            let hash = text_hash(&text);
            let current = index
                .entries
                .iter()
                .any(|existing| existing.handle == entry.namespaced && existing.text_hash == hash);
            if current {
                continue;
            }
            let vector = engine.embed(&text).map_err(|error| format!("{error}"))?;
            index.upsert(&entry.namespaced, hash, embedding_quant::quantize(&vector));
            embedded += 1;
        }
        index.save()?;
        tracing::info!(
            "tool-embedding warm-up: {} vector(s) total, {} embedded this pass",
            index.entries.len(),
            embedded
        );
        Ok(index)
    }
}

/// Full manual rebuild (`ctx_tools {"action":"reindex"}`): blocking, errors
/// surface to the caller, and the fresh store replaces the snapshot.
pub fn reindex(catalog: &[CatalogEntry], keys: &SearchKeys) -> Result<String, String> {
    let index = warm_blocking(catalog, keys)?;
    let total = index.entries.len();
    *index_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(index));
    set_warm(Warm::Ready);
    Ok(format!("Embeddings reindex ok ({total} tool vector(s))."))
}

/// Semantic scoring vectors for `shortlist`, only when the store is ready,
/// matches the current model, and covers 100% of the live catalog (partial
/// coverage would unfairly demote tools without vectors). The caller embeds
/// the query and applies `search.semantic_weight` / `semantic_min_cos`.
pub fn sem_context(
    catalog: &[CatalogEntry],
    keys: &SearchKeys,
) -> Option<HashMap<String, QuantizedVector>> {
    #[cfg(not(feature = "embeddings"))]
    {
        let _ = (catalog, keys);
        return None;
    }
    #[cfg(feature = "embeddings")]
    {
        let index = snapshot()?;
        sem_context_from_index(&index, catalog, keys)
    }
}

/// Same coverage check against an explicitly loaded store — used by the
/// blocking `check` trial, which reads the persisted index directly instead
/// of the process-shared snapshot (CLI processes never run the warm thread).
#[cfg(feature = "embeddings")]
pub fn sem_context_from_index(
    index: &ToolEmbeddingIndex,
    catalog: &[CatalogEntry],
    keys: &SearchKeys,
) -> Option<HashMap<String, QuantizedVector>> {
    let model = crate::core::embeddings::resolved_model_id();
    if index.model != model {
        return None;
    }
    let texts = catalog_texts(catalog, keys);
    let mut vectors = HashMap::new();
    for entry in catalog {
        let Some(hash) = texts.get(&entry.namespaced).map(|text| text_hash(text)) else {
            continue;
        };
        let Some(vector) = index
            .entries
            .iter()
            .find(|existing| existing.handle == entry.namespaced && existing.text_hash == hash)
        else {
            return None; // not fully covered
        };
        vectors.insert(entry.namespaced.clone(), vector.quant.clone());
    }
    Some(vectors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp_catalog::catalog::Catalog;

    fn entry(server: &str, tool: &str, desc: &str) -> CatalogEntry {
        CatalogEntry {
            server: server.into(),
            tool: tool.into(),
            namespaced: format!("{server}::{tool}"),
            description: desc.into(),
            params: String::new(),
            workspace_required: true,
        }
    }

    #[test]
    fn tool_text_includes_parts_server_keys_and_truncates() {
        let cat = Catalog {
            entries: vec![entry(
                "gitlab",
                "create_merge_request",
                "Create a merge request in a project",
            )],
            errors: vec![],
        };
        let entries = vec![crate::core::mcp_catalog::config::SearchKeysEntry {
            handle: "gitlab::create_merge_request".into(),
            keys: vec!["merge request".into(), "create mr".into()],
        }];
        let keys = SearchKeys::build(&entries, &cat);
        let text = tool_text(&cat.entries[0], &keys);
        assert!(text.starts_with("create merge request gitlab"), "{text}");
        assert!(text.contains("Create a merge request"), "{text}");
        assert!(text.contains("keys: merge request; create mr"), "{text}");
        // Long descriptions cut at a word boundary, never mid-word.
        let long_desc = "word ".repeat(400).trim_end().to_string();
        let long = Catalog {
            entries: vec![entry("web", "fetch", &long_desc)],
            errors: vec![],
        };
        let empty = SearchKeys::default();
        let text = tool_text(&long.entries[0], &empty);
        // Hard facts: the ellipsis marker exists and the result is bounded
        // well under the full 1999-char description.
        assert!(text.contains("…"), "{text}");
        assert!(text.len() < 1200, "len={} {text}", text.len());
    }

    #[test]
    fn text_hash_is_stable_and_sensitive() {
        assert_eq!(text_hash("abc"), text_hash("abc"));
        assert_ne!(text_hash("abc"), text_hash("abd"));
    }

    #[test]
    fn store_round_trip_uses_temp_data_dir() {
        let _data = crate::core::data_dir::isolated_data_dir();
        let quant = embedding_quant::quantize(&[1.0, 0.0, 0.0]);
        let mut index = ToolEmbeddingIndex {
            model: "all-MiniLM-L6-v2".into(),
            dimensions: 3,
            entries: Vec::new(),
        };
        index.upsert(
            "gitlab::create_merge_request",
            text_hash("t"),
            quant.clone(),
        );
        index.save().expect("save");
        let loaded = ToolEmbeddingIndex::load().expect("loaded");
        assert_eq!(loaded.model, "all-MiniLM-L6-v2");
        assert_eq!(loaded.get("gitlab::create_merge_request"), Some(&quant));
    }
}

//! Query router (#210): rank the aggregated catalog against a query.
//!
//! Reuses lean-ctx's existing [`BM25Index`] (ephemeral, in-memory, built per
//! query batch) so ranking behaviour matches `ctx_search`/`ctx_semantic_search`.
//!
//! Two modes ([`SearchConfig::legacy`]):
//! - `legacy = true` (default): unified.13 verbatim — BM25 over the unchanged
//!   chunk text plus the structural boost, deterministic, byte-identical.
//! - `legacy = false`: the same lexical score plus additive bonuses (name
//!   parts, curated keys; semantic arrives with the tool embedding store).
//!   The chunk text and the BM25 skeleton are *never* modified — bonuses are
//!   computed here, after scoring — so legacy scores stay byte-identical in
//!   both modes (shifting idf/doc length would silently change them all).

use crate::core::bm25_index::BM25Index;
use crate::core::content_chunk::{ContentChunk, ContentSource};
use crate::core::embedding_quant::{self, QuantizedVector};

use super::catalog::{Catalog, CatalogEntry};
use super::config::SearchConfig;
use super::search_keys::{SearchKeys, name_parts, normalize};
use std::collections::HashMap;

/// Lexical candidate depth for the v2 ranker (matches the trail's deep
/// window). The shallow legacy over-fetch (2×top_n) hides tools that BM25
/// ranks just below the visible top from the additive layers — live case:
/// `gitlab::create_merge_request` sat at lexical position 12 of 30, so its
/// key bonus could never lift it.
const V2_LEXICAL_DEPTH: usize = 30;

/// A ranked downstream tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredTool {
    pub entry: CatalogEntry,
    pub score: f64,
    /// Additive bonuses beyond the lexical score (always 0.0 in legacy
    /// mode) — recorded in the trail so replay can attribute flips.
    pub name_bonus: f64,
    pub key_bonus: f64,
    pub sem_bonus: f64,
    /// The key that earned [`Self::key_bonus`], if any.
    pub matched_key: Option<String>,
}

impl ScoredTool {
    fn legacy(entry: CatalogEntry, score: f64) -> Self {
        Self {
            entry,
            score,
            name_bonus: 0.0,
            key_bonus: 0.0,
            sem_bonus: 0.0,
            matched_key: None,
        }
    }
}

/// Semantic scoring context handed into [`shortlist`] when the tool-embedding
/// store is ready and fully covers the catalog (built by
/// `tool_embeddings::sem_context`).
pub struct SemBonus<'a> {
    /// Handle → int8 vector (current text hash).
    pub vectors: &'a HashMap<String, QuantizedVector>,
    /// L2-normalized query embedding (same model as the store).
    pub query: &'a [f32],
    pub weight: f64,
    pub min_cos: f64,
}

/// Rank the catalog against `query`, returning at most `top_n` tools.
///
/// Deterministic for a fixed (catalog, config, keys, sem): score descending,
/// ties broken by the `server::tool` handle ascending. An empty query returns
/// a stable prefix of the (already handle-sorted) catalog so `ctx_tools find`
/// always answers.
pub fn shortlist(
    catalog: &Catalog,
    query: &str,
    top_n: usize,
    search: &SearchConfig,
    keys: &SearchKeys,
    sem: Option<&SemBonus<'_>>,
) -> Vec<ScoredTool> {
    if catalog.entries.is_empty() || top_n == 0 {
        return Vec::new();
    }

    let q = query.trim();
    if q.is_empty() {
        return catalog
            .entries
            .iter()
            .take(top_n)
            .cloned()
            .map(|entry| ScoredTool::legacy(entry, 0.0))
            .collect();
    }

    let mut index = BM25Index::new();
    index.ingest_content_chunks(catalog.entries.iter().map(entry_to_chunk));

    // Over-fetch so post-dedup we can still fill top_n. Legacy keeps the
    // unified.13 depth (2×top_n, collect top_n survivors) for byte parity;
    // v2 widens the lexical candidate window to V2_LEXICAL_DEPTH so the
    // name/key/semantic bonuses can lift tools BM25 ranks below the visible top.
    let fetch_depth = if search.legacy {
        top_n.saturating_mul(2).max(top_n)
    } else {
        V2_LEXICAL_DEPTH.max(top_n)
    };
    let raw = index.search(q, fetch_depth);
    let mut seen = std::collections::HashSet::new();
    let mut scored: Vec<ScoredTool> = Vec::new();
    for r in raw {
        if !seen.insert(r.file_path.clone()) {
            continue;
        }
        if let Some(entry) = catalog.find(&r.file_path) {
            scored.push(ScoredTool::legacy(entry.clone(), r.score));
        }
        // unified.13 collected exactly `top_n` survivors in raw order — keep
        // that for byte parity (ties crossing the boundary must match).
        if search.legacy && scored.len() >= top_n {
            break;
        }
    }

    if search.legacy {
        // unified.13 verbatim: score order + handle tiebreak, nothing else.
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.entry.namespaced.cmp(&b.entry.namespaced))
        });
        scored.truncate(top_n);
        return scored;
    }

    // Semantic candidates (PR-C design: "semantics may add a tool with zero
    // lexical overlap" — the not-found class). With a ready store the vectors
    // cover the whole catalog, so every unranked entry becomes a zero-lexical
    // candidate for the bonus loop below; the `score > 0` filter keeps only
    // those the semantic (or key/name) layers actually admitted.
    if let Some(sem) = sem {
        let ranked: std::collections::HashSet<String> = scored
            .iter()
            .map(|tool| tool.entry.namespaced.clone())
            .collect();
        for entry in &catalog.entries {
            if !ranked.contains(&entry.namespaced) && sem.vectors.contains_key(&entry.namespaced) {
                scored.push(ScoredTool::legacy(entry.clone(), 0.0));
            }
        }
    }

    // Additive layers (the chunk text above is untouched — see module docs).
    let query_tokens = normalize(q);
    let query_terms: std::collections::HashSet<String> = q
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|term| term.len() >= 3)
        .map(str::to_ascii_lowercase)
        .collect();

    for tool in &mut scored {
        // Name-part bonus: fraction of the tool's snake_case name parts
        // present in the query, awarded from a 0.5 majority.
        let parts = name_parts(&tool.entry.tool);
        if !parts.is_empty() {
            let hits = parts
                .iter()
                .filter(|part| query_tokens.iter().any(|token| token == *part))
                .count();
            let share = hits as f64 / parts.len() as f64;
            if share >= 0.5 {
                tool.name_bonus = search.name_part_bonus * share;
            }
        }
        // Key bonus: a continuous full match earns the whole bonus; the best
        // partial token share earns half of it.
        let mut best: Option<(f64, String)> = None;
        if let Some(handle_keys) = keys.for_handle(&tool.entry.namespaced) {
            for key in handle_keys {
                let bonus = if key.contained_in(&query_tokens) {
                    search.key_phrase_bonus
                } else {
                    search.key_phrase_bonus * 0.5 * key.token_share(&query_tokens)
                };
                if bonus > 0.0 && best.as_ref().is_none_or(|(top, _)| bonus > *top) {
                    best = Some((bonus, key.tokens.join(" ")));
                }
            }
        }
        if let Some((bonus, key)) = best {
            tool.key_bonus = bonus;
            tool.matched_key = Some(key);
        }
        // Semantic bonus (PR-C): int8 dot against the normalized query ≈
        // cosine; gated by the per-call min_cos floor.
        if let Some(sem) = sem
            && let Some(vector) = sem.vectors.get(&tool.entry.namespaced)
        {
            let cos = embedding_quant::dot_quant(sem.query, vector).max(0.0);
            if cos >= sem.min_cos as f32 {
                tool.sem_bonus = sem.weight * cos as f64;
            }
        }
        tool.score += tool.name_bonus + tool.key_bonus + tool.sem_bonus;
    }

    // Exact-name pin: a tool whose bare name is a query term (the same rule
    // the structural boost uses) always sorts first, whatever the bonuses did.
    let pinned = |tool: &ScoredTool| query_terms.contains(&tool.entry.tool.to_ascii_lowercase());

    // Zero-lexical candidates the bonuses did not admit are dropped.
    scored.retain(|tool| tool.score > 0.0 || pinned(tool));

    scored.sort_by(|a, b| {
        pinned(b)
            .cmp(&pinned(a))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.entry.namespaced.cmp(&b.entry.namespaced))
    });

    // Relative noise cut (default 0.0 = disabled); pinned results survive it.
    if search.min_relative_score > 0.0 && !scored.is_empty() {
        let top = scored
            .iter()
            .find(|tool| pinned(tool))
            .or_else(|| scored.first())
            .map_or(0.0, |tool| tool.score);
        let threshold = search.min_relative_score * top.max(0.0);
        scored.retain(|tool| pinned(tool) || tool.score >= threshold);
    }

    scored.truncate(top_n);
    scored
}

/// Build a searchable chunk for one tool. The tool name + server + handle are
/// included up front so exact tool-name queries rank highly; the description and
/// parameters add recall.
fn entry_to_chunk(e: &CatalogEntry) -> ContentChunk {
    let content = format!(
        "{tool} {server} {ns}\n{desc}\nparameters: {params}",
        tool = e.tool,
        server = e.server,
        ns = e.namespaced,
        desc = e.description,
        params = e.params,
    );
    ContentChunk {
        origin: None,
        file_path: e.namespaced.clone(),
        symbol_name: e.tool.clone(),
        kind: crate::core::bm25_index::ChunkKind::Other,
        start_line: 0,
        end_line: 0,
        content,
        tokens: Vec::new(),
        token_count: 0,
        source: ContentSource::default(),
        references: Vec::new(),
        metadata: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp_catalog::{config, search_keys};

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

    fn sample() -> Catalog {
        Catalog {
            entries: vec![
                entry("fs", "read_file", "Read the contents of a file from disk"),
                entry("fs", "write_file", "Write contents to a file on disk"),
                entry("git", "commit", "Create a git commit with a message"),
                entry("git", "log", "Show the git commit history log"),
                entry("web", "fetch", "Fetch a web page over http and return html"),
            ],
            errors: vec![],
        }
    }

    fn legacy_search() -> SearchConfig {
        SearchConfig::default()
    }

    fn v2_search() -> SearchConfig {
        SearchConfig {
            legacy: false,
            ..SearchConfig::default()
        }
    }

    fn no_keys() -> search_keys::SearchKeys {
        search_keys::SearchKeys::default()
    }

    fn keys_for(handle: &str, keys: &[&str]) -> search_keys::SearchKeys {
        let entries = vec![config::SearchKeysEntry {
            handle: handle.to_string(),
            keys: keys.iter().map(|k| (*k).to_string()).collect(),
        }];
        let cat = sample();
        search_keys::SearchKeys::build(&entries, &cat)
    }

    #[test]
    fn ranks_relevant_tool_first() {
        let cat = sample();
        let top = shortlist(
            &cat,
            "commit message to git",
            3,
            &legacy_search(),
            &no_keys(),
            None,
        );
        assert!(!top.is_empty());
        assert_eq!(top[0].entry.namespaced, "git::commit");
        assert!(top.len() <= 3);
    }

    #[test]
    fn is_deterministic_across_runs() {
        let cat = sample();
        let a = shortlist(
            &cat,
            "read file from disk",
            4,
            &legacy_search(),
            &no_keys(),
            None,
        );
        let b = shortlist(
            &cat,
            "read file from disk",
            4,
            &legacy_search(),
            &no_keys(),
            None,
        );
        let ha: Vec<&str> = a.iter().map(|s| s.entry.namespaced.as_str()).collect();
        let hb: Vec<&str> = b.iter().map(|s| s.entry.namespaced.as_str()).collect();
        assert_eq!(ha, hb);
        assert_eq!(a[0].entry.namespaced, "fs::read_file");
    }

    #[test]
    fn empty_query_returns_stable_prefix() {
        let cat = sample();
        let top = shortlist(&cat, "   ", 2, &legacy_search(), &no_keys(), None);
        assert_eq!(top.len(), 2);
        // catalog is handle-sorted upstream; here the sample is already sorted.
        assert_eq!(top[0].entry.namespaced, "fs::read_file");
    }

    #[test]
    fn empty_catalog_or_zero_n_is_empty() {
        let empty = Catalog::default();
        assert!(shortlist(&empty, "anything", 5, &legacy_search(), &no_keys(), None).is_empty());
        assert!(shortlist(&sample(), "anything", 0, &legacy_search(), &no_keys(), None).is_empty());
    }

    #[test]
    fn never_exceeds_top_n() {
        let cat = sample();
        let top = shortlist(
            &cat,
            "file disk git web fetch commit log read write",
            2,
            &legacy_search(),
            &no_keys(),
            None,
        );
        assert!(top.len() <= 2);
    }

    #[test]
    fn legacy_ignores_keys_and_bonuses() {
        let cat = sample();
        let keys = keys_for("git::log", &["commit message"]);
        let legacy = shortlist(&cat, "commit message", 3, &legacy_search(), &keys, None);
        // Legacy: git::commit wins on BM25, no key bonus applied anywhere.
        assert_eq!(legacy[0].entry.namespaced, "git::commit");
        assert!(legacy.iter().all(|tool| tool.key_bonus == 0.0));

        let v2 = shortlist(&cat, "commit message", 3, &v2_search(), &keys, None);
        // v2: "commit" pins git::commit first (exact bare name beats any
        // bonus — the sum of new bonuses is capped below the +32 pin gap),
        // but the full continuous key match lifts git::log to second with
        // the bonus recorded for the trail.
        assert_eq!(v2[0].entry.namespaced, "git::commit");
        assert_eq!(v2[1].entry.namespaced, "git::log");
        assert_eq!(v2[1].matched_key.as_deref(), Some("commit message"));
        assert!((v2[1].key_bonus - 16.0).abs() < 1e-9);
    }

    #[test]
    fn name_part_bonus_scales_with_share() {
        let cat = sample();
        // "file" covers 1 of read_file's 2 parts → half the bonus.
        let half = shortlist(&cat, "file", 5, &v2_search(), &no_keys(), None);
        let read_half = half
            .iter()
            .find(|tool| tool.entry.tool == "read_file")
            .expect("read_file matched");
        assert!((read_half.name_bonus - 3.0).abs() < 1e-9);
        // "read file" covers both parts → full bonus, ranking above
        // write_file which only shares "file".
        let full = shortlist(&cat, "read file", 5, &v2_search(), &no_keys(), None);
        let read_pos = full
            .iter()
            .position(|tool| tool.entry.tool == "read_file")
            .expect("read_file matched");
        let write_pos = full
            .iter()
            .position(|tool| tool.entry.tool == "write_file")
            .expect("write_file matched");
        assert!(read_pos < write_pos);
        let read_full = &full[read_pos];
        assert!((read_full.name_bonus - 6.0).abs() < 1e-9);
    }

    #[test]
    fn exact_name_pin_beats_bonus_inflated_rivals() {
        let cat = sample();
        let keys = keys_for("web::fetch", &["commit"]);
        let top = shortlist(&cat, "commit", 5, &v2_search(), &keys, None);
        // git::commit is pinned by its exact bare name even though web::fetch
        // collects a full key bonus.
        assert_eq!(top[0].entry.namespaced, "git::commit");
    }

    #[test]
    fn min_relative_score_cuts_noise_but_keeps_pinned() {
        let cat = sample();
        let mut search = v2_search();
        search.min_relative_score = 0.5;
        let keys = keys_for("web::fetch", &["commit"]);
        let top = shortlist(&cat, "commit", 5, &search, &keys, None);
        assert_eq!(top[0].entry.namespaced, "git::commit");
        // Low-scoring non-pinned entries fall below the 0.5× top-score cut.
        assert!(top.len() < 5);
    }

    #[test]
    fn semantic_bonus_lifts_cosine_match() {
        let cat = Catalog {
            entries: vec![
                entry("gitlab", "create_merge_request", "Create a merge request"),
                entry("web", "merge_widgets", "Merge two widget files"),
            ],
            errors: vec![],
        };
        // Both tools match lexically ("merge"); only cosine decides the order.
        let query = vec![1.0, 0.0, 0.0];
        let mut vectors = HashMap::new();
        vectors.insert(
            "gitlab::create_merge_request".to_string(),
            crate::core::embedding_quant::quantize(&query),
        );
        vectors.insert(
            "web::merge_widgets".to_string(),
            crate::core::embedding_quant::quantize(&[0.0, 1.0, 0.0]),
        );
        let sem = SemBonus {
            vectors: &vectors,
            query: &query,
            weight: 8.0,
            min_cos: 0.35,
        };
        let top = shortlist(
            &cat,
            "merge please",
            2,
            &v2_search(),
            &no_keys(),
            Some(&sem),
        );
        assert_eq!(top[0].entry.namespaced, "gitlab::create_merge_request");
        assert!((top[0].sem_bonus - 8.0).abs() < 0.01);
        // Below the cos floor the bonus stays zero.
        assert!(top[1].sem_bonus.abs() < 1e-9);
    }

    #[test]
    fn v2_key_lifts_tool_below_lexical_window() {
        // 10 blockers outrank the target lexically (target sits around rank
        // 11, outside the legacy 2×top_n over-fetch of 6) — live case:
        // gitlab::create_merge_request at lexical position 12.
        let mut entries = Vec::new();
        for index in 0..10 {
            entries.push(entry(
                "gitlab",
                &format!("mr_bulk_{index}"),
                "create merge request create merge request update merge request",
            ));
        }
        entries.push(entry(
            "gitlab",
            "create_merge_request",
            "Create a merge request in a project",
        ));
        let cat = Catalog {
            entries,
            errors: vec![],
        };
        // Built against THIS catalog: keys_for() targets the sample() catalog
        // and would silently orphan the handle.
        let key_entries = vec![config::SearchKeysEntry {
            handle: "gitlab::create_merge_request".to_string(),
            keys: vec!["create merge request".to_string()],
        }];
        let keys = search_keys::SearchKeys::build(&key_entries, &cat);

        let legacy = shortlist(
            &cat,
            "create merge request for release",
            3,
            &legacy_search(),
            &keys,
            None,
        );
        assert!(
            legacy
                .iter()
                .all(|tool| tool.entry.namespaced != "gitlab::create_merge_request"),
            "precondition: target is outside the legacy shallow window"
        );

        let v2 = shortlist(
            &cat,
            "create merge request for release",
            3,
            &v2_search(),
            &keys,
            None,
        );
        assert_eq!(v2[0].entry.namespaced, "gitlab::create_merge_request");
        assert!((v2[0].key_bonus - 16.0).abs() < 1e-9);
        assert!(v2[0].name_bonus > 0.0);
    }

    #[test]
    fn semantic_adds_tool_without_lexical_overlap() {
        let cat = Catalog {
            entries: vec![
                entry("ops", "deploy_widget", "Deploy widgets to servers"),
                entry("ops", "ping_service", "Ping the service"),
            ],
            errors: vec![],
        };
        // The query shares no token with either tool: BM25 yields nothing.
        let query = vec![1.0, 0.0, 0.0];
        let mut vectors = HashMap::new();
        vectors.insert(
            "ops::deploy_widget".to_string(),
            crate::core::embedding_quant::quantize(&query),
        );
        vectors.insert(
            "ops::ping_service".to_string(),
            crate::core::embedding_quant::quantize(&[0.0, 1.0, 0.0]),
        );
        let sem = SemBonus {
            vectors: &vectors,
            query: &query,
            weight: 8.0,
            min_cos: 0.35,
        };

        // v2 admits the semantic candidate; the orthogonal tool is dropped.
        let v2 = shortlist(&cat, "zzz qqq www", 3, &v2_search(), &no_keys(), Some(&sem));
        assert_eq!(v2.len(), 1);
        assert_eq!(v2[0].entry.namespaced, "ops::deploy_widget");
        assert!((v2[0].sem_bonus - 8.0).abs() < 0.01);

        // Legacy ignores semantics entirely (byte parity with unified.13).
        let legacy = shortlist(
            &cat,
            "zzz qqq www",
            3,
            &legacy_search(),
            &no_keys(),
            Some(&sem),
        );
        assert!(legacy.is_empty());
    }
}

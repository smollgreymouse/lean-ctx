//! MCP Tool-Catalog Federation (#210) — **Engine pillar**.
//!
//! Federates downstream MCP servers into lean-ctx's tool surface. Instead of injecting every downstream tool schema into the system
//! prompt (the "more tools → less adoption" tax), the catalog:
//!
//! 1. aggregates the downstream catalogs ([`catalog`]) behind a TTL cache,
//! 2. ranks them per query with BM25 ([`router`]) into a top-N **ChoiceCard**
//!    shortlist, and
//! 3. proxies the actual call to the owning server ([`client`]).
//!
//! Net effect: unlimited downstream tools at (roughly) constant context cost.
//! Fully no-op until `[mcp_catalog] enabled = true` in config.

pub mod adapters;
mod binary_pin;
pub mod catalog;
pub mod client;
pub mod config;
pub mod memento;
/// Browser OAuth for HTTP servers (#1391); needs the reqwest client that ships
/// with `http-server`.
#[cfg(feature = "http-server")]
pub(crate) mod oauth;
pub mod pool;
pub mod postprocess;
pub mod router;
pub mod search_keys;
pub mod search_stats;
pub mod search_trail;
pub mod tool_embeddings;

pub use catalog::Catalog;
pub use config::{
    GatewayConfig, GatewayServer, ResolvedTransport, SearchConfig, SecretMementoRef, TransportKind,
    server_allowed_in_scope,
};
pub use memento::SecretMementoStore;
pub use router::ScoredTool;
pub use search_trail::CallAttribution;

use serde_json::{Map, Value};

use std::collections::HashMap;

use crate::core::embedding_quant::QuantizedVector;

/// Outcome of a `find` query: the ranked shortlist plus catalog context.
pub struct FindOutcome {
    pub query: String,
    pub scored: Vec<ScoredTool>,
    /// Ranking mode used: `"legacy"` or `"lexical+keys"` (semantic joins in
    /// PR-C). Recorded in the trail.
    pub mode: &'static str,
    /// Candidate window for trail/`stats` (plan: depth 30, so the "cut off
    /// below top_n" miss class stays measurable after a mode flip).
    pub deep: Vec<ScoredTool>,
    pub errors: Vec<String>,
    pub catalog_size: usize,
    pub server_count: usize,
}

/// Rank the downstream catalog against `query` and return the top-N shortlist.
pub async fn find(cfg: &GatewayConfig, query: &str) -> FindOutcome {
    let cat = catalog::get(cfg).await;
    let keys = search_keys::SearchKeys::build(&cfg.search_keys, &cat);
    // PR-C: kick the one-shot warm-up thread when semantics are enabled; the
    // bonus below only applies once the store is ready and fully covered.
    let mut query_embedding: Option<Vec<f32>> = None;
    let mut sem_vectors: Option<HashMap<String, QuantizedVector>> = None;
    let mut sem_weight = 0.0f64;
    if !cfg.search.legacy && cfg.search.semantic_enabled() {
        tool_embeddings::ensure_warm(&cat.entries, &keys);
        // No-embeddings builds compile the semantic layer out entirely.
        #[cfg(feature = "embeddings")]
        {
            if let Some(engine) = crate::core::embeddings::try_shared_engine()
                && let Ok(embedding) = engine.embed_query(query)
                && let Some(vectors) = tool_embeddings::sem_context(&cat.entries, &keys)
            {
                query_embedding = Some(embedding);
                sem_vectors = Some(vectors);
                sem_weight = cfg.search.semantic_weight;
            }
        }
    }
    let sem = query_embedding
        .as_ref()
        .zip(sem_vectors.as_ref())
        .map(|(query_vec, vectors)| router::SemBonus {
            vectors,
            query: query_vec,
            weight: sem_weight,
            min_cos: cfg.search.semantic_min_cos,
        });
    let mode = if cfg.search.legacy {
        "legacy"
    } else {
        match (sem.as_ref(), tool_embeddings::state_tag()) {
            (Some(_), _) => "+semantic",
            (_, "warming" | "cold") => "warming",
            (_, "ready") => "stale", // enabled but coverage < 100%
            _ => "lexical+keys",
        }
    };
    let scored = router::shortlist(
        &cat,
        query,
        cfg.effective_top_n(),
        &cfg.search,
        &keys,
        sem.as_ref(),
    );
    // Deep window for the trail: a second pass at depth 30 (own BM25 build;
    // the catalog is small) so miss classes are comparable across mode flips.
    let deep = router::shortlist(&cat, query, 30, &cfg.search, &keys, sem.as_ref());
    FindOutcome {
        query: query.to_string(),
        catalog_size: cat.entries.len(),
        server_count: cat.server_names().len(),
        errors: cat.errors.clone(),
        scored,
        mode,
        deep,
    }
}

/// Proxy a `server::tool` call to its owning downstream server.
///
/// `project_root` is the caller's project root, forwarded to the output
/// post-processor so L3 consolidation (#1095) can index the result into the
/// project's stores. Empty disables project-scoped indexing.
pub async fn proxy(
    cfg: &GatewayConfig,
    handle: &str,
    arguments: Map<String, Value>,
    project_root: &str,
) -> Result<String, String> {
    proxy_with_progress(cfg, handle, arguments, project_root, None, None).await
}

/// Proxy a `server::tool` call and optionally forward downstream MCP progress.
#[allow(clippy::too_many_arguments)]
pub async fn proxy_with_progress(
    cfg: &GatewayConfig,
    handle: &str,
    arguments: Map<String, Value>,
    project_root: &str,
    progress: Option<client::ProgressCallback>,
    attribution: Option<&CallAttribution>,
) -> Result<String, String> {
    let (server_name, tool) = catalog::split_namespaced(handle)
        .ok_or_else(|| format!("invalid tool handle `{handle}` (expected `server::tool`)"))?;
    let server = cfg
        .active_servers()
        .find(|s| s.name == server_name)
        .ok_or_else(|| format!("unknown or disabled gateway server `{server_name}`"))?;
    let resolved = server.resolve()?;
    let timeout = std::time::Duration::from_secs(cfg.call_timeout_secs.max(1));
    let call =
        client::proxy_call_with_progress(&resolved, tool, arguments, timeout, progress).await;
    // Tool-search trail (PR-B, replacing the P5 stub): attribute every
    // proxied call to its handle + outcome. A transport failure or a
    // downstream `is_error` counts as an error. Side-channel only — never
    // touches the returned text (output determinism).
    match &call {
        Ok(result) => {
            let downstream_error = result.is_error.unwrap_or(false);
            search_trail::record_call(
                attribution,
                handle,
                !downstream_error,
                downstream_error.then_some("downstream"),
            );
        }
        Err(_) => {
            search_trail::record_call(attribution, handle, false, Some("transport"));
        }
    }
    let result = call?;
    // Downstream output is untrusted content (#866): redact secrets + audit it
    // before it enters the model context.
    let scrubbed = client::result_to_text(&result);
    let _ = server_name;
    if result.is_error.unwrap_or(false) {
        // Error text is surfaced verbatim (already scrubbed) — never compressed
        // or spilled, so the failure reason stays fully legible.
        return Err(format!(
            "downstream `{handle}` reported an error:\n{scrubbed}"
        ));
    }
    // Deeper addon integration: apply lean-ctx's own context-engineering to the
    // downstream output (compress / spill+handle / index). No-op unless any
    // `gateway.*_output` flag is set.
    let text = postprocess::process(cfg, server, tool, scrubbed, project_root);
    Ok(text)
}

/// Per-server tool counts (for `ctx_tools list`).
pub async fn servers_overview(cfg: &GatewayConfig) -> String {
    let cat = catalog::get(cfg).await;
    let mut out = String::new();
    let configured: Vec<&GatewayServer> = cfg.servers.iter().collect();
    out.push_str(&format!(
        "gateway: {} configured server(s), {} tool(s) aggregated\n\n",
        configured.len(),
        cat.entries.len()
    ));
    for s in configured {
        let count = cat.entries.iter().filter(|e| e.server == s.name).count();
        let state = if s.enabled { "enabled" } else { "disabled" };
        out.push_str(&format!(
            "- {name} [{transport}, {state}] — {count} tool(s)\n",
            name = s.name,
            transport = s.transport.as_str(),
        ));
    }
    if !cat.errors.is_empty() {
        out.push_str("\nunavailable:\n");
        for e in &cat.errors {
            out.push_str(&format!("  ⚠ {e}\n"));
        }
    }
    out
}

/// Render a [`FindOutcome`] as compact ChoiceCards for the model.
pub fn render_cards(outcome: &FindOutcome) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "gateway: {matched} tool(s) for \"{query}\" (catalog: {total} tool(s) across {servers} server(s))\n",
        matched = outcome.scored.len(),
        query = outcome.query.trim(),
        total = outcome.catalog_size,
        servers = outcome.server_count,
    ));

    if outcome.scored.is_empty() {
        out.push_str("\nNo matching downstream tools. Try broader terms, or `ctx_tools {\"action\":\"list\"}`.\n");
    } else {
        out.push('\n');
        for (i, st) in outcome.scored.iter().enumerate() {
            let desc = first_line(&st.entry.description);
            out.push_str(&format!(
                "{n}. {handle}",
                n = i + 1,
                handle = st.entry.namespaced
            ));
            if !desc.is_empty() {
                out.push_str(&format!(" — {desc}"));
            }
            out.push('\n');
            if !st.entry.params.is_empty() {
                out.push_str(&format!("   params: {}\n", st.entry.params));
            }
        }
        out.push_str(
            "\nInvoke one with:\n  ctx_tools {\"action\":\"call\",\"tool\":\"<server::tool>\",\"arguments\":{ ... }}\n",
        );
    }

    if !outcome.errors.is_empty() {
        out.push_str("\nunavailable:\n");
        for e in &outcome.errors {
            out.push_str(&format!("  ⚠ {e}\n"));
        }
    }
    out
}

fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.len() > 100 {
        format!("{}…", &line[..line.floor_char_boundary(100)])
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::mcp_catalog::catalog::CatalogEntry;

    fn outcome() -> FindOutcome {
        FindOutcome {
            query: "commit".into(),
            scored: vec![ScoredTool {
                entry: CatalogEntry {
                    server: "git".into(),
                    tool: "commit".into(),
                    namespaced: "git::commit".into(),
                    description: "Create a git commit with a message".into(),
                    params: "message*, all".into(),
                    workspace_required: true,
                },
                score: 3.2,
                name_bonus: 0.0,
                key_bonus: 0.0,
                sem_bonus: 0.0,
                matched_key: None,
            }],
            errors: vec![],
            catalog_size: 24,
            server_count: 3,
            mode: "legacy",
            deep: Vec::new(),
        }
    }

    #[test]
    fn render_cards_includes_handle_and_params() {
        let s = render_cards(&outcome());
        assert!(s.contains("git::commit"));
        assert!(s.contains("params: message*, all"));
        assert!(s.contains("catalog: 24 tool(s) across 3 server(s)"));
        assert!(s.contains("\"action\":\"call\""));
    }

    #[test]
    fn render_cards_handles_empty_match() {
        let mut o = outcome();
        o.scored.clear();
        let s = render_cards(&o);
        assert!(s.contains("No matching downstream tools"));
    }

    #[test]
    fn first_line_truncates() {
        let long = "a".repeat(200);
        assert!(first_line(&long).ends_with('…'));
        assert_eq!(first_line("one\ntwo"), "one");
    }
}

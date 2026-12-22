//! `ctx_tools` business logic (#210): the MCP Tool-Catalog meta-tool.
//!
//! Keeps the registered wrapper thin: this module owns config gating, action
//! routing, and driving the async [`mcp_catalog`] from the synchronous tool
//! handler. The MCP dispatch layer wraps handlers in `block_in_place`, so an ambient
//! runtime handle is available there. The CLI `call` path has no ambient
//! runtime, so `run` falls back to building its own current_thread runtime
//! (see `Rt`) instead of panicking on `Handle::current()`.

use std::sync::OnceLock;

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::core::config::Config;
use crate::core::embedding_quant::QuantizedVector;
use crate::core::mcp_catalog;

const DISABLED_HINT: &str = "gateway is disabled. Enable it in ~/.lean-ctx/config.toml:\n\
     [gateway]\n\
     enabled = true\n\n\
     [[gateway.servers]]\n\
     name = \"fs\"\n\
     transport = \"stdio\"\n\
     command = \"mcp-server-filesystem\"\n\
     args = [\"/path/to/dir\"]";

/// Process-lifetime runtime for gateway async calls.
///
/// Tool handlers run inside `spawn_blocking` (#1018), so the ambient server
/// runtime cannot be entered with `Handle::block_on`. A fresh runtime per call
/// is also incorrect: pooled downstream MCP sessions spawn background tasks on
/// that runtime, and dropping it immediately after the call leaves stale
/// `RunningService` objects in the global pool. Keep one dedicated multi-thread
/// runtime alive for the process instead, so pooled stdio/HTTP sessions really
/// survive across `ctx_tools` calls.
struct Rt(&'static tokio::runtime::Runtime);

impl Rt {
    fn new() -> Result<Self, String> {
        static GATEWAY_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
        match GATEWAY_RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("lean-ctx-gateway")
                .enable_all()
                .build()
                .map_err(|e| format!("failed to start runtime for gateway: {e}"))
        }) {
            Ok(runtime) => Ok(Self(runtime)),
            Err(error) => Err(error.clone()),
        }
    }

    fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.0.block_on(fut)
    }
}
/// Execute a `ctx_tools` action, returning response text or an error message.
///
/// `project_root` is the caller's project root (from `ToolContext`); it is
/// forwarded to [`mcp_catalog::proxy`] so output post-processing (#1095) can index
/// downstream results into the project's stores. Empty = no project scope.
pub fn run(args: &Map<String, Value>, project_root: &str) -> Result<String, String> {
    run_with_progress(
        args,
        project_root,
        crate::core::authority_mode::AuthorityMode::Legacy,
        None,
        None,
    )
}

/// Trusted scope view of the downstream config: only servers allowed by
/// [`server_allowed_in_scope`] survive. The shared catalog is never mutated —
/// this filtered config feeds only the calls below, so a rootless query cannot
/// change what bound sessions (or the dashboard) see.
fn scoped_gateway(
    cfg: &mcp_catalog::GatewayConfig,
    authority_mode: crate::core::authority_mode::AuthorityMode,
) -> mcp_catalog::GatewayConfig {
    let mut scoped = cfg.clone();
    scoped.servers = cfg
        .servers
        .iter()
        .filter(|server| mcp_catalog::server_allowed_in_scope(authority_mode, server))
        .cloned()
        .collect();
    scoped
}

/// Execute a ctx_tools action with optional UI-only downstream progress forwarding.
#[allow(clippy::too_many_arguments)]
pub fn run_with_progress(
    args: &Map<String, Value>,
    project_root: &str,
    authority_mode: crate::core::authority_mode::AuthorityMode,
    progress: Option<mcp_catalog::client::ProgressCallback>,
    attribution: Option<&mcp_catalog::CallAttribution>,
) -> Result<String, String> {
    let cfg = Config::load();
    if !cfg.gateway.enabled_effective() {
        return Err(DISABLED_HINT.to_string());
    }
    // One trusted policy snapshot drives every action (list/find/refresh/call),
    // applied before ranking, transport creation or discovery. In rootless
    // scope only servers explicitly configured with `workspace_required=false`
    // are reachable — a handle, alias or cold call for anything else is denied
    // before a downstream process is spawned or a socket is opened.
    let gateway = scoped_gateway(&cfg.gateway, authority_mode);
    if gateway.active_servers().next().is_none() {
        if authority_mode.is_rootless() && cfg.gateway.active_servers().next().is_some() {
            return Err(
                "rootless (no-workspace) mode: every configured downstream server requires \
                 workspace authority. Restart with an explicit workspace root, or mark \
                 independently verified integrations with `workspace_required = false` in the \
                 trusted global gateway configuration."
                    .to_string(),
            );
        }
        return Err(
            "gateway is enabled but no downstream servers are configured \
             (add one or more [[gateway.servers]] entries)."
                .to_string(),
        );
    }

    // L4: expose any compression-integration addon as a named lean-ctx
    // compressor (once per process). No-op when none are configured.
    mcp_catalog::adapters::compression::ensure_registered(&cfg.gateway);

    let action = args.get("action").and_then(Value::as_str).unwrap_or("find");
    let rt = Rt::new()?;

    match action {
        "find" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let outcome = rt.block_on(mcp_catalog::find(&gateway, &query));
            // Trail (PR-B): side-channel record — never affects the response.
            let shown: Vec<(String, f64)> = outcome
                .scored
                .iter()
                .map(|tool| (tool.entry.namespaced.clone(), tool.score))
                .collect();
            let deep: Vec<(String, f64)> = outcome
                .deep
                .iter()
                .map(|tool| (tool.entry.namespaced.clone(), tool.score))
                .collect();
            mcp_catalog::search_trail::record_find(
                attribution,
                &query,
                outcome.mode,
                gateway.effective_top_n(),
                outcome.catalog_size,
                outcome.server_count,
                outcome.errors.len(),
                &shown,
                &deep,
                &gateway.search,
            );
            Ok(mcp_catalog::render_cards(&outcome))
        }
        "list" => Ok(rt.block_on(mcp_catalog::servers_overview(&gateway))),
        "refresh" => {
            mcp_catalog::catalog::invalidate();
            mcp_catalog::search_trail::record_refresh(attribution);
            let outcome = rt.block_on(mcp_catalog::find(&gateway, ""));
            Ok(format!(
                "gateway catalog refreshed.\n\n{}",
                mcp_catalog::render_cards(&outcome)
            ))
        }
        "call" => {
            let tool = args.get("tool").and_then(Value::as_str).ok_or_else(|| {
                "call requires 'tool' — a `server::tool` handle from `ctx_tools find`".to_string()
            })?;
            let arguments = match args.get("arguments") {
                Some(Value::Object(m)) => m.clone(),
                None | Some(Value::Null) => Map::new(),
                Some(_) => return Err("'arguments' must be a JSON object".to_string()),
            };
            // Pre-transport policy check, covering the missing-catalog-entry
            // case too: the owning server must exist in the scoped (allowed)
            // view before any downstream transport is created.
            if let Some((server_name, _)) = mcp_catalog::catalog::split_namespaced(tool)
                && !gateway
                    .active_servers()
                    .any(|server| server.name == server_name)
            {
                return Err(format!(
                    "downstream server `{server_name}` is unavailable in this scope"
                ));
            }
            rt.block_on(mcp_catalog::proxy_with_progress(
                &gateway,
                tool,
                arguments,
                project_root,
                progress,
                attribution,
            ))
        }
        "stats" => {
            let since = args.get("since").and_then(Value::as_str);
            Ok(mcp_catalog::search_stats::stats_report(since))
        }
        "reindex" => {
            let cat = rt.block_on(mcp_catalog::catalog::get(&gateway));
            let keys = mcp_catalog::search_keys::SearchKeys::build(&gateway.search_keys, &cat);
            mcp_catalog::tool_embeddings::reindex(&cat.entries, &keys)
        }
        "status" => status_text(
            &gateway,
            &rt,
            args.get("handles")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        "check" => check_run(args, &gateway, &rt),
        other => Err(format!(
            "invalid action '{other}' (use: find, call, list, refresh, stats, status, check, reindex)"
        )),
    }
}

/// `status`: effective search settings, profile, key validation and trail
/// state — the post-`harr leanctx apply` control the ritual relies on
/// (`config validate` cannot see the new section).
fn status_text(
    gateway: &mcp_catalog::config::GatewayConfig,
    rt: &Rt,
    handles: bool,
) -> Result<String, String> {
    let search = &gateway.search;
    let cat = rt.block_on(mcp_catalog::catalog::get(gateway));
    let keys = mcp_catalog::search_keys::SearchKeys::build(&gateway.search_keys, &cat);
    let mut out = String::new();
    out.push_str(&format!(
        "tool-search status: ranker={} bonuses(name={}, key={}) min_relative_score={} semantic={} (weight {}, min cos {}) trail_query={} trail_max_lines={}",
        if search.legacy {
            "legacy (unified.13 verbatim)"
        } else {
            "lexical+keys"
        },
        search.name_part_bonus,
        search.key_phrase_bonus,
        search.min_relative_score,
        search.semantic,
        search.semantic_weight,
        search.semantic_min_cos,
        search.trail_query,
        search.trail_max_lines,
    ));
    out.push_str(&format!(
        "\nprofile: {}",
        mcp_catalog::search_trail::current_profile()
            .as_deref()
            .unwrap_or("(none)")
    ));
    out.push_str(&format!(
        "\ncatalog: {} tool(s) across {} server(s), {} fetch error(s)",
        cat.entries.len(),
        cat.server_names().len(),
        cat.errors.len(),
    ));
    out.push_str(&format!(
        "\nkeys: {} handle(s) loaded, {} orphan(s) ignored, {} rejection(s){}",
        keys.loaded_handles(),
        keys.orphans.len(),
        keys.rejected.len(),
        if search.legacy {
            " — INACTIVE while legacy ranking is on"
        } else {
            ""
        },
    ));
    for reason in keys.rejected.iter().take(5) {
        out.push_str(&format!("\n  rejected: {reason}"));
    }
    for orphan in keys.orphans.iter().take(5) {
        out.push_str(&format!("\n  orphan: {orphan}"));
    }
    out.push_str(&format!(
        "\nsemantic: {}",
        mcp_catalog::tool_embeddings::state_line(search.semantic_enabled())
    ));
    if let Some(path) = mcp_catalog::search_trail::trail_path() {
        let (lines, bytes) = std::fs::read_to_string(&path)
            .map(|content| (content.lines().count(), content.len()))
            .unwrap_or((0, 0));
        out.push_str(&format!(
            "\ntrail: {} ({} line(s), {} byte(s))",
            path.display(),
            lines,
            bytes,
        ));
    } else {
        out.push_str("\ntrail: <state_dir unavailable>");
    }
    if handles {
        out.push_str(&format!("\nhandles ({}):", cat.entries.len()));
        for entry in &cat.entries {
            out.push_str(&format!("\n  {}", entry.namespaced));
        }
    }
    Ok(out)
}

/// `check`: run probe cases (query → expected handle) against the live
/// catalog with trial keys/settings; `compare: true` also runs the legacy
/// ranker for an A/B delta in the same call. A key is accepted only when the
/// expected tool lands first.
fn check_run(
    args: &Map<String, Value>,
    gateway: &mcp_catalog::config::GatewayConfig,
    rt: &Rt,
) -> Result<String, String> {
    let cases =
        args.get("cases")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                "check requires 'cases': [{\"query\": \"...\", \"expect\": \"server::tool\"}]"
                    .to_string()
            })?
            .iter()
            .map(|case| {
                let query = case
                    .get("query")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "each case needs a string 'query'".to_string())?;
                let expect = case.get("expect").and_then(Value::as_str).ok_or_else(|| {
                    "each case needs a string 'expect' (server::tool)".to_string()
                })?;
                Ok((query.to_string(), expect.to_string()))
            })
            .collect::<Result<Vec<(String, String)>, String>>()?;
    if cases.is_empty() {
        return Err("check: 'cases' is empty".to_string());
    }

    // Trial keys override same-handle entries from the config.
    let mut entries = gateway.search_keys.clone();
    if let Some(Value::Object(provided)) = args.get("keys") {
        for (handle, keys) in provided {
            let keys: Vec<String> = keys
                .as_array()
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            entries.retain(|entry| &entry.handle != handle);
            entries.push(mcp_catalog::config::SearchKeysEntry {
                handle: handle.clone(),
                keys,
            });
        }
    }
    let mut search = gateway.search.clone();
    if let Some(Value::Object(settings)) = args.get("settings") {
        if let Some(value) = settings.get("legacy").and_then(Value::as_bool) {
            search.legacy = value;
        }
        if let Some(value) = settings.get("key_phrase_bonus").and_then(Value::as_f64) {
            search.key_phrase_bonus = value;
        }
        if let Some(value) = settings.get("name_part_bonus").and_then(Value::as_f64) {
            search.name_part_bonus = value;
        }
        if let Some(value) = settings.get("min_relative_score").and_then(Value::as_f64) {
            search.min_relative_score = value;
        }
        if let Some(value) = settings.get("semantic_weight").and_then(Value::as_f64) {
            search.semantic_weight = value;
        }
        if let Some(value) = settings.get("semantic_min_cos").and_then(Value::as_f64) {
            search.semantic_min_cos = value;
        }
        if let Some(value) = settings.get("semantic").and_then(Value::as_str) {
            search.semantic = value.to_string();
        }
    }

    let cat = rt.block_on(mcp_catalog::catalog::get(gateway));
    let keys = mcp_catalog::search_keys::SearchKeys::build(&entries, &cat);
    let compare = args
        .get("compare")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verbose = args
        .get("verbose")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Semantic trial: when the effective trial settings enable semantics,
    // load the engine blocking and the persisted store (100% coverage of the
    // live catalog required) — check is the calibration gate for semantic
    // weights. The compare arm's legacy ranker ignores the layer regardless.
    #[cfg(feature = "embeddings")]
    let sem_state: Option<(
        &'static crate::core::embeddings::EmbeddingEngine,
        HashMap<String, QuantizedVector>,
    )> = if search.semantic_enabled() {
        let engine = crate::core::embeddings::shared_engine().ok_or_else(|| {
            format!(
                "check: semantic requested but the embedding engine is unavailable ({})",
                crate::core::embeddings::shared_engine_failure()
                    .unwrap_or_else(|| "unknown cause".to_string())
            )
        })?;
        let index = mcp_catalog::tool_embeddings::ToolEmbeddingIndex::load().ok_or_else(|| {
            "check: semantic requested but the tool-embedding store is missing — \
             run ctx_tools {\"action\":\"reindex\"} first"
                .to_string()
        })?;
        let vectors =
            mcp_catalog::tool_embeddings::sem_context_from_index(&index, &cat.entries, &keys)
                .ok_or_else(|| {
                    "check: semantic requested but the tool-embedding store does not fully \
                     cover the catalog — run ctx_tools {\"action\":\"reindex\"}"
                        .to_string()
                })?;
        Some((engine, vectors))
    } else {
        None
    };
    #[cfg(not(feature = "embeddings"))]
    if search.semantic_enabled() {
        return Err(
            "check: semantic requested but this binary was built without the embeddings feature"
                .to_string(),
        );
    }

    let run_one = |search: &mcp_catalog::SearchConfig,
                   query: &str|
     -> Result<Vec<(String, f64)>, String> {
        #[cfg(feature = "embeddings")]
        let sem_owned: Option<(Vec<f32>, &HashMap<String, QuantizedVector>)> = match (
            sem_state.as_ref(),
            !search.legacy && search.semantic_enabled(),
        ) {
            (Some((engine, vectors)), true) => Some((
                engine
                    .embed_query(query)
                    .map_err(|error| format!("{error}"))?,
                vectors,
            )),
            _ => None,
        };
        #[cfg(not(feature = "embeddings"))]
        let sem_owned: Option<(Vec<f32>, &HashMap<String, QuantizedVector>)> = None;
        let sem = sem_owned
            .as_ref()
            .map(|(query_vec, vectors)| mcp_catalog::router::SemBonus {
                vectors,
                query: query_vec.as_slice(),
                weight: search.semantic_weight,
                min_cos: search.semantic_min_cos,
            });
        Ok(mcp_catalog::router::shortlist(
            &cat,
            query,
            gateway.effective_top_n(),
            search,
            &keys,
            sem.as_ref(),
        )
        .into_iter()
        .map(|tool| (tool.entry.namespaced.clone(), tool.score))
        .collect())
    };

    let mut out = format!(
        "check: catalog={} tool(s), servers={}, trials={}{}",
        cat.entries.len(),
        cat.server_names().len(),
        cases.len(),
        if compare { " + legacy compare" } else { "" },
    );
    let mut hit1 = 0usize;
    let mut hitn = 0usize;
    let mut mrr_sum = 0.0;
    let mut legacy_better = 0usize;
    for (index, (query, expect)) in cases.iter().enumerate() {
        let scored = run_one(&search, query)?;
        let position = scored
            .iter()
            .position(|(handle, _)| handle == expect)
            .map(|index| index + 1);
        let first = scored
            .first()
            .map(|(handle, _)| handle.as_str())
            .unwrap_or("-");
        let ok = position == Some(1);
        if ok {
            hit1 += 1;
        }
        if let Some(position) = position {
            hitn += 1;
            mrr_sum += 1.0 / position as f64;
        }
        out.push_str(&format!(
            "\n{}. {} {} pos={} first={first} shown={}",
            index + 1,
            if ok { "ok " } else { "miss" },
            query,
            position.map_or("-".to_string(), |p| p.to_string()),
            scored.len()
        ));
        if verbose {
            let top: Vec<&str> = scored
                .iter()
                .take(3)
                .map(|(handle, _)| handle.as_str())
                .collect();
            out.push_str(&format!(" top=[{}]", top.join(", ")));
        }
        if compare {
            let legacy = run_one(
                &mcp_catalog::SearchConfig {
                    legacy: true,
                    ..search.clone()
                },
                query,
            )?;
            let legacy_pos = legacy
                .iter()
                .position(|(handle, _)| handle == expect)
                .map(|index| index + 1);
            if let (Some(new), Some(old)) = (position, legacy_pos)
                && new > old
            {
                legacy_better += 1;
            }
            out.push_str(&format!(
                " [legacy pos={}]",
                legacy_pos.map_or("-".to_string(), |p| p.to_string())
            ));
        }
    }
    let total = cases.len();
    out.push_str(&format!(
        "\nsummary: hit@1={hit1}/{total} hit@n={hitn}/{total} mrr={:.3}{}",
        mrr_sum / total as f64,
        if compare {
            format!(" v2_worse_than_legacy_on={legacy_better}")
        } else {
            String::new()
        }
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// With the gateway disabled (default), every action returns the enable hint
    /// without touching the network. We assert this in a fresh runtime since
    /// `run` resolves a runtime handle.
    #[test]
    fn disabled_gateway_returns_hint() {
        let _env_lock = crate::core::data_dir::test_env_lock();
        // Ensure no env override flips it on.
        crate::test_env::remove_var("LEAN_CTX_GATEWAY");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let args = json!({ "action": "find", "query": "anything" });
        let out = rt
            .block_on(async { tokio::task::block_in_place(|| run(args.as_object().unwrap(), "")) });
        // Either disabled (no global config) — the dominant case in CI — or, if a
        // developer machine has it enabled, we still must not panic. We only
        // assert the message shape in the disabled/empty case.
        if let Err(e) = out {
            assert!(e.contains("gateway is disabled") || e.contains("no downstream"));
        }
    }

    /// CLI-Pfad-Regression (#ctx_tools): `run` wird OHNE ambienten Tokio-Runtime
    /// aufgerufen (wie `lean-ctx call ctx_tools …`). Der process-lifetime gateway
    /// runtime darf auch hier niemals paniken.
    #[test]
    fn run_without_ambient_runtime_does_not_panic() {
        let _env_lock = crate::core::data_dir::test_env_lock();
        crate::test_env::remove_var("LEAN_CTX_GATEWAY");
        let args = json!({ "action": "list" });
        let _ = run(args.as_object().unwrap(), ""); // Ok|Err, niemals Panic
    }
    #[test]
    // The spawned task must live on the shared process-lifetime runtime, so the
    // handle is awaited from a later `Rt` — the yield-then-await split is the
    // point of the test, not an accident (clippy::async_yields_async).
    #[allow(clippy::async_yields_async)]
    fn gateway_runtime_survives_between_tool_calls() {
        let first = Rt::new().expect("gateway runtime");
        let (tx, rx) = tokio::sync::oneshot::channel::<u8>();
        let task = first.block_on(async {
            tokio::spawn(async move { rx.await.expect("runtime stayed alive") })
        });
        // Rt wraps a &'static runtime and is not Drop; releasing the handle
        // documents that the task must survive the caller's handle going away.
        let _ = first;

        let second = Rt::new().expect("same gateway runtime");
        let value = second.block_on(async move {
            tx.send(7).expect("receiver still alive");
            task.await.expect("gateway task was not cancelled")
        });
        assert_eq!(value, 7);
    }

    /// Rootless scope: the trusted policy snapshot keeps only servers with the
    /// explicit config opt-out, while bound/legacy scope keeps everything.
    #[test]
    fn scoped_gateway_filters_by_authority_scope() {
        use crate::core::authority_mode::AuthorityMode;

        let needs_workspace = mcp_catalog::GatewayServer {
            name: "codegraph".into(),
            ..Default::default()
        };
        let workspace_free = mcp_catalog::GatewayServer {
            name: "gitlab".into(),
            workspace_required: false,
            ..Default::default()
        };
        let cfg = mcp_catalog::GatewayConfig {
            servers: vec![needs_workspace, workspace_free],
            ..Default::default()
        };

        let rootless = scoped_gateway(&cfg, AuthorityMode::None);
        assert_eq!(rootless.servers.len(), 1);
        assert_eq!(rootless.servers[0].name, "gitlab");

        let bound = scoped_gateway(&cfg, AuthorityMode::Workspace);
        assert_eq!(bound.servers.len(), 2);
        let legacy = scoped_gateway(&cfg, AuthorityMode::Legacy);
        assert_eq!(legacy.servers.len(), 2);
    }
}

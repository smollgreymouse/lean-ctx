// SPDX-License-Identifier: Apache-2.0
//! Append-only tool-search trail (PR-B): `tool-search.jsonl` beside the
//! events journal.
//!
//! One JSON line per event, written under an interprocess lock on a stable
//! companion inode (rotation renames the data file — the same reason the
//! events journal locks a companion). The trail is a side channel: nothing it
//! records ever changes the returned text. Query text is rendered per
//! `[gateway.search] trail_query`; UTC timestamps; rotation by line count.
//!
//! Per the plan: empty queries (the `refresh` re-`find` and no-action calls)
//! are navigation, not searches, and are never recorded as `find`.

use std::io::Write as _;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{SearchConfig, TrailQueryMode};

/// Per-call attribution snapshot for the trail (PR-B). Sourced at dispatch
/// time from the same fields metering uses (presence agent id, session id);
/// plain `Option<String>` fields so the synchronous `ctx_tools` handler never
/// takes tokio locks. Lives in core so both the server layer (ToolContext)
/// and the gateway trail read one definition.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallAttribution {
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub profile: Option<String>,
}

/// Default rotation limit; the config value overrides it.
pub const TRAIL_MAX_LINES: usize = 4000;

pub fn trail_path() -> Option<std::path::PathBuf> {
    crate::core::paths::state_dir()
        .ok()
        .map(|dir| dir.join("tool-search.jsonl"))
}

/// The profile selector as lean-ctx itself sees it: the env var wins, the
/// persisted `config_profile` is the fallback (Codex and the CLI have no env
/// selector).
pub fn current_profile() -> Option<String> {
    if let Ok(value) = std::env::var("LEAN_CTX_CONFIG_PROFILE") {
        let trimmed = value.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    crate::core::config::Config::load().config_profile.clone()
}

fn attribution_fields(attribution: Option<&CallAttribution>) -> Value {
    match attribution {
        None => json!({}),
        Some(snapshot) => json!({
            "session_id": snapshot.session_id,
            "agent_id": snapshot.agent_id,
            "profile": snapshot.profile,
        }),
    }
}

fn query_field(mode: TrailQueryMode, query: &str) -> Value {
    match mode {
        TrailQueryMode::Full => json!(query),
        TrailQueryMode::Tokens => {
            let tokens: Vec<String> = query
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .filter(|part| !part.is_empty())
                .map(str::to_lowercase)
                .collect();
            json!(tokens)
        }
        TrailQueryMode::None => Value::Null,
    }
}

/// A query term is the tool's exact bare name (same ≥3-char rule as the
/// structural boost).
fn exact_pinned(query: &str, shown: &[(String, f64)]) -> Value {
    let terms: Vec<String> = query
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|term| term.len() >= 3)
        .map(str::to_ascii_lowercase)
        .collect();
    if terms.is_empty() {
        return Value::Null;
    }
    shown
        .iter()
        .find(|(handle, _)| {
            let tool = handle.rsplit("::").next().unwrap_or_default();
            terms.contains(&tool.to_ascii_lowercase())
        })
        .map(|(handle, _)| json!(handle))
        .unwrap_or(Value::Null)
}

/// Append one line under the companion-file lock, rotating at `max_lines`.
fn append_line(value: &Value, max_lines: usize) {
    use fs2::FileExt;

    let Some(path) = trail_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("jsonl.lock"))
    else {
        return;
    };
    if lock.lock_exclusive().is_err() {
        return;
    }

    // Best-effort by design: a trail write must never fail a find/call.
    let _ = (|| -> std::io::Result<()> {
        if let Ok(content) = std::fs::read_to_string(&path)
            && content.lines().count() >= max_lines.max(1)
        {
            let old = path.with_extension("jsonl.old");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&path, old)?;
        }
        let mut line = serde_json::to_vec(&value).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(&line)
    })();
    drop(lock);
}

/// Record one `find`. Empty queries (refresh re-`find`, missing `query` arg)
/// are navigation and are skipped.
#[allow(clippy::too_many_arguments)]
pub fn record_find(
    attribution: Option<&CallAttribution>,
    query: &str,
    outcome_mode: &str,
    top_n: usize,
    catalog_size: usize,
    server_count: usize,
    error_count: usize,
    shown: &[(String, f64)],
    deep: &[(String, f64)],
    search: &SearchConfig,
) {
    if query.trim().is_empty() {
        return;
    }
    let value = json!({
        "event": "find",
        "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "attribution": attribution_fields(attribution),
        "query": query_field(search.trail_mode(), query),
        "mode": outcome_mode,
        "top_n": top_n,
        "catalog_size": catalog_size,
        "servers": server_count,
        "errors": error_count,
        "shown": shown
            .iter()
            .map(|(handle, score)| json!({"h": handle, "s": score}))
            .collect::<Vec<_>>(),
        "deep": deep.iter().map(|(handle, _)| json!(handle)).collect::<Vec<_>>(),
        "exact": exact_pinned(query, shown),
    });
    append_line(&value, search.trail_max_lines);
}

/// Record one proxied `call`: handle, outcome, coarse error kind. Arguments
/// are never recorded.
pub fn record_call(
    attribution: Option<&CallAttribution>,
    handle: &str,
    ok: bool,
    error_kind: Option<&str>,
) {
    let value = json!({
        "event": "call",
        "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "attribution": attribution_fields(attribution),
        "handle": handle,
        "ok": ok,
        "error_kind": error_kind,
    });
    append_line(&value, TRAIL_MAX_LINES);
}

/// Record a `refresh` (catalog rebuild + navigation find).
pub fn record_refresh(attribution: Option<&CallAttribution>) {
    let value = json!({
        "event": "refresh",
        "ts": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "attribution": attribution_fields(attribution),
    });
    append_line(&value, TRAIL_MAX_LINES);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_field_modes() {
        assert_eq!(
            query_field(TrailQueryMode::Full, "Find  CodeGraph!"),
            json!("Find  CodeGraph!")
        );
        assert_eq!(
            query_field(TrailQueryMode::Tokens, "Find  CodeGraph!"),
            json!(["find", "codegraph"])
        );
        assert_eq!(query_field(TrailQueryMode::None, "anything"), Value::Null);
    }

    #[test]
    fn exact_pinned_matches_bare_name() {
        let shown = vec![
            ("codegraph::codegraph_explore".to_string(), 42.0),
            ("gitlab::verify_namespace".to_string(), 1.0),
        ];
        // Pin requires the tool's exact bare NAME as a query term — the
        // server name alone ("codegraph") does not pin; that case is the
        // key-bonus layer's job.
        assert_eq!(
            exact_pinned("codegraph pin index status", &shown),
            Value::Null
        );
        assert_eq!(
            exact_pinned("run codegraph_explore for me", &shown),
            json!("codegraph::codegraph_explore")
        );
        assert_eq!(
            exact_pinned("verify_namespace for repo", &shown),
            json!("gitlab::verify_namespace")
        );
        assert_eq!(exact_pinned("namespace path things", &shown), Value::Null);
        // Short terms (<3 chars) never pin, mirroring the structural boost.
        assert_eq!(exact_pinned("ci", &shown), Value::Null);
    }

    #[test]
    fn empty_query_is_navigation_and_skips_find_records() {
        // record_find returns before touching the disk for empty queries;
        // assert the observable contract: no panic and no file creation in a
        // state_dir-less environment (path resolution is best-effort).
        record_find(
            None,
            "   ",
            "legacy",
            3,
            10,
            2,
            0,
            &[],
            &[],
            &SearchConfig::default(),
        );
    }
}

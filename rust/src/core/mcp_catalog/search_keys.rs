// SPDX-License-Identifier: Apache-2.0
//! Curated tool-search keys (PR-B of the tool-search plan).
//!
//! Keys are trusted gateway configuration (`[[gateway.search_keys]]`,
//! rendered by harr): per-handle phrases agents are likely to type, matched
//! against `ctx_tools find` queries as a bounded bonus in `shortlist`. This
//! module owns normalization, static validation (reserved names, size caps)
//! and the match arithmetic. Orphans (handles absent from the live catalog)
//! are ignored for ranking and counted for `stats`/`status`.

use std::collections::HashMap;

use super::catalog::Catalog;
use super::config::SearchKeysEntry;

/// Maximum keys per handle; extras are dropped (and recorded as rejected).
pub const MAX_KEYS_PER_HANDLE: usize = 8;
/// Maximum tokens per key; longer keys are rejected as useless phrases.
pub const MAX_KEY_TOKENS: usize = 6;

/// A validated key for one handle: normalized token sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedKey {
    pub tokens: Vec<String>,
}

impl NormalizedKey {
    /// Fraction of this key's tokens present anywhere in `query` (0.0..=1.0).
    pub fn token_share(&self, query: &[String]) -> f64 {
        if self.tokens.is_empty() {
            return 0.0;
        }
        let hits = self
            .tokens
            .iter()
            .filter(|token| query.iter().any(|q| q == *token))
            .count();
        hits as f64 / self.tokens.len() as f64
    }

    /// True when this key's whole token sequence occurs continuously in
    /// `query` (the full-match case that earns [`super::config::SearchConfig`]
    /// `key_phrase_bonus`).
    pub fn contained_in(&self, query: &[String]) -> bool {
        if self.tokens.is_empty() || self.tokens.len() > query.len() {
            return false;
        }
        query
            .windows(self.tokens.len())
            .any(|window| window == self.tokens.as_slice())
    }
}

/// Lowercase, split on non-alphanumeric/underscore characters, drop empties.
/// Shared by keys, queries and tool names so matching is symmetric.
pub fn normalize(text: &str) -> Vec<String> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Tool-name parts for the `name` bonus: snake_case split, parts < 2 chars
/// dropped, lowercase.
pub fn name_parts(tool: &str) -> Vec<String> {
    tool.split('_')
        .filter(|part| part.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

/// Result of loading `[[gateway.search_keys]]` against the live catalog.
#[derive(Debug, Default, Clone)]
pub struct SearchKeys {
    by_handle: HashMap<String, Vec<NormalizedKey>>,
    /// Handles not present in the catalog (ignored for ranking).
    pub orphans: Vec<String>,
    /// Rejected keys with reasons (validation transparency for `status`).
    pub rejected: Vec<String>,
}

impl SearchKeys {
    /// Validate and index the configured entries against `catalog`.
    pub fn build(entries: &[SearchKeysEntry], catalog: &Catalog) -> Self {
        let mut keys = Self::default();

        for entry in entries {
            if catalog.find(&entry.handle).is_none() {
                keys.orphans.push(entry.handle.clone());
                continue;
            }
            let mut validated: Vec<NormalizedKey> = Vec::new();
            if entry.keys.len() > MAX_KEYS_PER_HANDLE {
                keys.rejected.push(format!(
                    "{}: {} extra keys dropped (cap {MAX_KEYS_PER_HANDLE})",
                    entry.handle,
                    entry.keys.len() - MAX_KEYS_PER_HANDLE
                ));
            }
            for key in entry.keys.iter().take(MAX_KEYS_PER_HANDLE) {
                let tokens = normalize(key);
                if tokens.is_empty() {
                    keys.rejected.push(format!(
                        "{}: {key:?} — empty after normalization",
                        entry.handle
                    ));
                    continue;
                }
                if tokens.len() > MAX_KEY_TOKENS {
                    keys.rejected.push(format!(
                        "{}: {key:?} — more than {MAX_KEY_TOKENS} tokens",
                        entry.handle
                    ));
                    continue;
                }
                // A key must never duplicate another tool's bare name — as a
                // single token ("search_dashboards") or as spaced words
                // ("create merge request" vs create_merge_request): either
                // form would statically hijack that tool's queries.
                let hijacks = catalog.entries.iter().any(|other| {
                    if other.namespaced == entry.handle {
                        return false;
                    }
                    let name = normalize(&other.tool);
                    name == tokens
                        || (name.len() == 1
                            && name_parts(&other.tool) == tokens
                            && tokens.len() > 1)
                });
                if hijacks {
                    keys.rejected.push(format!(
                        "{}: {key:?} — matches another tool's bare name",
                        entry.handle
                    ));
                    continue;
                }
                validated.push(NormalizedKey { tokens });
            }
            if !validated.is_empty() {
                keys.by_handle.insert(entry.handle.clone(), validated);
            }
        }
        keys
    }

    pub fn for_handle(&self, namespaced: &str) -> Option<&[NormalizedKey]> {
        self.by_handle.get(namespaced).map(Vec::as_slice)
    }

    pub fn loaded_handles(&self) -> usize {
        self.by_handle.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog() -> Catalog {
        Catalog {
            entries: vec![
                super::super::catalog::CatalogEntry {
                    server: "gitlab".into(),
                    tool: "create_merge_request".into(),
                    namespaced: "gitlab::create_merge_request".into(),
                    description: "Create a merge request".into(),
                    params: String::new(),
                    workspace_required: true,
                },
                super::super::catalog::CatalogEntry {
                    server: "grafana".into(),
                    tool: "search_dashboards".into(),
                    namespaced: "grafana::search_dashboards".into(),
                    description: "Search dashboards".into(),
                    params: String::new(),
                    workspace_required: true,
                },
            ],
            errors: vec![],
        }
    }

    fn entries(values: serde_json::Value) -> Vec<SearchKeysEntry> {
        serde_json::from_value(values).expect("valid entries")
    }

    #[test]
    fn normalizes_and_matches_contiguously() {
        let key = NormalizedKey {
            tokens: normalize("codegraph"),
        };
        assert_eq!(key.tokens, vec!["codegraph".to_string()]);
        assert!(key.contained_in(&normalize("show me codegraph status")));
        assert!(key.contained_in(&normalize("CodeGraph")));
        assert!(!key.contained_in(&normalize("code graph status")));
    }

    #[test]
    fn token_share_counts_present_tokens() {
        let key = NormalizedKey {
            tokens: vec!["create".into(), "merge".into(), "request".into()],
        };
        let query = normalize("create request for release");
        assert!((key.token_share(&query) - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(key.token_share(&normalize("nothing")), 0.0);
        assert_eq!(key.token_share(&normalize("create merge request")), 1.0);
    }

    #[test]
    fn build_drops_orphans_and_reserved_names() {
        let cat = catalog();
        let keys = SearchKeys::build(
            &entries(json!([
                {"handle": "gitlab::create_merge_request", "keys": ["merge request", "create mr"]},
                {"handle": "gitlab::missing_tool", "keys": ["gone"]},
                {"handle": "gitlab::create_merge_request", "keys": ["search_dashboards"]},
                {"handle": "grafana::search_dashboards", "keys": ["create merge request"]}
            ])),
            &cat,
        );
        assert_eq!(keys.orphans, vec!["gitlab::missing_tool".to_string()]);
        // A key matching another tool's bare name is rejected.
        assert!(
            keys.rejected
                .iter()
                .any(|reason| reason.contains("another tool's bare name")
                    && reason.contains("search_dashboards"))
        );
        assert_eq!(
            keys.for_handle("gitlab::create_merge_request")
                .map(<[_]>::len),
            Some(2)
        );
        assert_eq!(
            keys.for_handle("grafana::search_dashboards")
                .map(<[_]>::len),
            None
        );
    }

    #[test]
    fn build_caps_keys_per_handle() {
        let cat = catalog();
        let many: Vec<String> = (0..12)
            .map(|index| format!("phrase {index} here"))
            .collect();
        let keys = SearchKeys::build(
            &entries(json!([{"handle": "grafana::search_dashboards", "keys": many}])),
            &cat,
        );
        assert_eq!(
            keys.for_handle("grafana::search_dashboards")
                .map(<[_]>::len),
            Some(MAX_KEYS_PER_HANDLE)
        );
    }

    #[test]
    fn name_parts_drop_short_fragments() {
        assert_eq!(
            name_parts("create_merge_request"),
            vec![
                "create".to_string(),
                "merge".to_string(),
                "request".to_string()
            ]
        );
        assert_eq!(name_parts("a_b_tools"), vec!["tools".to_string()]);
    }
}

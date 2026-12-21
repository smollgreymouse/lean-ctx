//! Tool-search trail statistics (PR-B): chain reconstruction, miss classes
//! and the T1/T2/T3 summaries — computed read-only from the trail, on demand
//! (`ctx_tools {"action":"stats"}`) or by the mimir ritual.
//!
//! Definitions (plan §4/§7): a chain is the `find`-sequence an agent ran for
//! one intent, closed by a `call` (the called handle is the *label*) or left
//! open at end-of-trail (abandoned). Every `find` that did not itself present
//! the labelled handle is a miss, classified by where the label was at that
//! moment: in `shown` → unrecognized, in `deep` → cut off, absent → not
//! found. A chain ending without a call is the "nothing there" class. A
//! `call` with no open chain is a direct policy call and is counted
//! separately — that is the normal exact-handle path, not a miss.

use std::collections::HashMap;

use serde_json::Value;

use super::search_trail::trail_path;

/// One recorded `find` relevant to chain reconstruction.
#[derive(Debug, Clone)]
struct FindEvent {
    /// Stable chain key: `session_id|agent_id` (the raw attribution key).
    key: String,
    query: String,
    mode: String,
    top_n: usize,
    shown: Vec<String>,
    deep: Vec<String>,
}

struct Chain {
    finds: Vec<FindEvent>,
    taken: Option<String>,
}

fn event_key(map: Option<&Value>) -> String {
    map.and_then(|value| value.as_object())
        .map(|map| {
            format!(
                "{}|{}",
                map.get("session_id").and_then(Value::as_str).unwrap_or(""),
                map.get("agent_id").and_then(Value::as_str).unwrap_or("")
            )
        })
        .unwrap_or_else(|| "|".to_string())
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| match item {
                    Value::String(handle) => Some(handle.clone()),
                    Value::Object(map) => {
                        map.get("h").and_then(Value::as_str).map(str::to_string)
                    }
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_trail(content: &str, since: Option<&str>) -> (Vec<FindEvent>, Vec<(String, String, String)>, usize) {
    let mut finds = Vec::new();
    let mut calls = Vec::new();
    let mut refreshes = 0usize;
    for line in content.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let kind = event.get("event").and_then(Value::as_str).unwrap_or("");
        if since.is_some() {
            let ts = event.get("ts").and_then(Value::as_str).unwrap_or("");
            if ts.as_bytes() < since.unwrap().as_bytes() {
                continue;
            }
        }
        let key = event_key(event.get("attribution"));
        match kind {
            "find" => {
                let query = match event.get("query") {
                    Some(Value::String(text)) => text.clone(),
                    Some(Value::Array(tokens)) => tokens
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                    _ => String::new(),
                };
                if query.trim().is_empty() {
                    continue;
                }
                let shown = string_list(event.get("shown"));
                let deep = {
                    let mut deep = string_list(event.get("deep"));
                    // Union with shown keeps "cut off" meaningful even when a
                    // legacy-mode trail stored a short deep window.
                    for handle in &shown {
                        if !deep.contains(handle) {
                            deep.push(handle.clone());
                        }
                    }
                    deep
                };
                finds.push(FindEvent {
                    key: key.clone(),
                    query,
                    mode: event
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("legacy")
                        .to_string(),
                    top_n: event
                        .get("top_n")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    shown,
                    deep,
                });
            }
            "call" => {
                let handle = event
                    .get("handle")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let ok = event.get("ok").and_then(Value::as_bool).unwrap_or(true);
                calls.push((key, handle, if ok { "ok" } else { "error" }.to_string()));
            }
            "refresh" => refreshes += 1,
            _ => {}
        }
    }
    (finds, calls, refreshes)
}

/// One miss-class bucket name per find that did not present the label.
fn classify(find: &FindEvent, taken: &str) -> Option<&'static str> {
    if find.shown.iter().any(|handle| handle == taken) {
        None // the label was visible — no miss here
    } else if find.deep.iter().any(|handle| handle == taken) {
        Some("cut_off")
    } else {
        Some("not_found")
    }
}

/// Compute the report from explicit trail content (unit-testable core).
pub fn stats_report_from(content: &str, since: Option<&str>) -> String {
    let (finds, calls, refreshes) = parse_trail(content, since);

    // Reconstruct chains: finds open/extend a chain per session key; a call
    // then closes the open chain with its handle as the label. (Calls are
    // processed after finds so an interleaved trail closes, not orphans.)
    let mut chains: Vec<Chain> = Vec::new();
    let mut open: HashMap<String, usize> = HashMap::new();
    for find in &finds {
        match open.get(&find.key).copied() {
            Some(index) => chains[index].finds.push(find.clone()),
            None => {
                chains.push(Chain {
                    finds: vec![find.clone()],
                    taken: None,
                });
                open.insert(find.key.clone(), chains.len() - 1);
            }
        }
    }
    let mut failed_calls = 0usize;
    let mut direct_calls = 0usize;
    for (key, handle, status) in &calls {
        if status == "error" {
            failed_calls += 1;
        }
        match open.remove(key) {
            Some(index) => chains[index].taken = Some(handle.clone()),
            None => direct_calls += 1, // no open chain: a direct policy call
        }
    }

    let mut classes: HashMap<&'static str, usize> = HashMap::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut win_first = 0usize;
    let mut single_find_chains = 0usize;
    let mut multi_find_chains = 0usize;
    let mut abandoned = 0usize;
    let mut finds_per_taken: Vec<usize> = Vec::new();
    let mut cards_per_call = 0usize;
    let mut calls_with_label = 0usize;
    let mut registry: Vec<String> = Vec::new();
    let mut mode_counts: HashMap<&str, usize> = HashMap::new();

    for chain in &chains {
        for find in &chain.finds {
            *mode_counts.entry(find.mode.as_str()).or_default() += 1;
        }
        let Some(taken) = chain.taken.as_ref() else {
            abandoned += 1;
            *classes.entry("nothing").or_default() += chain.finds.len();
            registry.push(format!(
                "  ABANDONED: {}",
                chain
                    .finds
                    .iter()
                    .map(|find| find.query.as_str())
                    .collect::<Vec<_>>()
                    .join(" | ")
            ));
            continue;
        };
        calls_with_label += 1;
        finds_per_taken.push(chain.finds.len());
        // All finds except the last presented the label but were re-searched:
        // the "unrecognized" flavour is recorded via position data below; the
        // miss class applies to finds where the label was NOT visible.
        for find in chain.finds.iter().take(chain.finds.len().saturating_sub(1)) {
            if let Some(class) = classify(find, taken) {
                *classes.entry(class).or_default() += 1;
            } else {
                *classes.entry("unrecognized").or_default() += 1;
            }
        }
        let last = chain.finds.last().expect("chains always have finds");
        match last.shown.iter().position(|handle| handle == taken) {
            Some(index) => {
                let position = index + 1;
                positions.push(position);
                if position == 1 {
                    win_first += 1;
                }
                if chain.finds.len() == 1 {
                    single_find_chains += 1;
                } else {
                    multi_find_chains += 1;
                }
                cards_per_call += last.shown.len();
                if chain.finds.len() > 1 {
                    registry.push(format!(
                        "  REFORMULATED: {} | {}  ->  {taken} (pos {position})",
                        chain.finds
                            .iter()
                            .take(chain.finds.len() - 1)
                            .map(|find| find.query.as_str())
                            .collect::<Vec<_>>()
                            .join(" | "),
                        last.query
                    ));
                } else {
                    registry.push(format!("  HIT: {} -> {taken} (pos {position})", last.query));
                }
            }
            None => {
                let class = classify(last, taken).unwrap_or("not_found");
                *classes.entry(class).or_default() += 1;
                registry.push(format!(
                    "  BLIND CALL: {}  ->  {taken}",
                    last.query
                ));
            }
        }
    }

    let sessions: std::collections::HashSet<String> = finds
        .iter()
        .map(|find| find.key.clone())
        .collect();
    let sessions = sessions.len();
    let taken_chains = chains.iter().filter(|chain| chain.taken.is_some()).count();
    let total_finds = finds.len();
    let closed = taken_chains + abandoned;
    let mut out = String::new();
    out.push_str(&format!(
        "tool-search stats: sessions={sessions} finds={total_finds} calls(closed)={taken_chains} abandoned={abandoned} direct_calls={direct_calls} failed_calls={failed_calls} refreshes={refreshes}"
    ));
    if total_finds > 0 {
        out.push_str(&format!(
            "\nT1: taken_rate={} ({taken_chains}/{closed}) win_first={} ({}/{taken_chains}) single_find={} reformulated={} median_pos={:?}",
            if closed > 0 {
                format!("{:.2}", taken_chains as f64 / closed as f64)
            } else {
                "n/a".to_string()
            },
            if taken_chains > 0 {
                format!("{:.2}", win_first as f64 / taken_chains as f64)
            } else {
                "n/a".to_string()
            },
            win_first,
            single_find_chains,
            multi_find_chains,
            {
                let mut sorted = positions.clone();
                sorted.sort_unstable();
                sorted.get(sorted.len() / 2).copied()
            }
        ));
        out.push_str(&format!(
            "\nT2: finds_per_taken={:?} cards_per_call_avg={:?} modes={:?}",
            (!finds_per_taken.is_empty()).then(|| {
                let sum: usize = finds_per_taken.iter().sum();
                format!("{:.2}", sum as f64 / finds_per_taken.len() as f64)
            }),
            (calls_with_label > 0).then(|| {
                format!("{:.2}", cards_per_call as f64 / calls_with_label as f64)
            }),
            mode_counts
        ));
    }
    out.push_str(&format!(
        "\nT3/misses: unrecognized={} cut_off={} not_found={} nothing={}",
        classes.get("unrecognized").copied().unwrap_or(0),
        classes.get("cut_off").copied().unwrap_or(0),
        classes.get("not_found").copied().unwrap_or(0),
        classes.get("nothing").copied().unwrap_or(0),
    ));
    if !registry.is_empty() {
        out.push_str("\nregistry (query chain -> labelled handle):");
        for line in registry.iter().take(50) {
            out.push('\n');
            out.push_str(line);
        }
    }
    out
}

/// Live entry point: read the trail and report.
pub fn stats_report(since: Option<&str>) -> String {
    match trail_path().and_then(|path| std::fs::read_to_string(path).ok()) {
        Some(content) if !content.trim().is_empty() => stats_report_from(&content, since),
        _ => "tool-search stats: trail is empty or missing — no searches recorded yet.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trail() -> String {
        [
            r#"{"event":"find","ts":"2026-12-21T10:00:00.000Z","attribution":{"session_id":"s1","agent_id":"a1"},"query":"codegraph pin index repository path status","mode":"legacy","top_n":3,"catalog_size":397,"servers":8,"errors":0,"shown":[{"h":"codegraph::codegraph_explore","s":5.0},{"h":"gitlab::verify_namespace","s":1.0},{"h":"grafana::search_dashboards","s":1.0}],"deep":["codegraph::codegraph_explore","gitlab::verify_namespace","grafana::search_dashboards","gitlab::pipeline_status"],"exact":null}"#,
            r#"{"event":"find","ts":"2026-12-21T10:00:05.000Z","attribution":{"session_id":"s1","agent_id":"a1"},"query":"codegraph","mode":"legacy","top_n":3,"catalog_size":397,"servers":8,"errors":0,"shown":[{"h":"codegraph::codegraph_explore","s":4.0}],"deep":["codegraph::codegraph_explore"],"exact":null}"#,
            r#"{"event":"call","ts":"2026-12-21T10:00:07.000Z","attribution":{"session_id":"s1","agent_id":"a1"},"handle":"codegraph::codegraph_explore","ok":true,"error_kind":null}"#,
            r#"{"event":"find","ts":"2026-12-21T10:01:00.000Z","attribution":{"session_id":"s2","agent_id":"a1"},"query":"deploy dashboard thing","mode":"legacy","top_n":3,"catalog_size":397,"servers":8,"errors":0,"shown":[{"h":"grafana::search_dashboards","s":2.0}],"deep":["grafana::search_dashboards"],"exact":null}"#,
            r#"{"event":"call","ts":"2026-12-21T10:01:03.000Z","attribution":{"session_id":"s2","agent_id":"a1"},"handle":"grafana::search_dashboards","ok":true,"error_kind":null}"#,
            r#"{"event":"find","ts":"2026-12-21T10:02:00.000Z","attribution":{"session_id":"s3","agent_id":"a2"},"query":"create release tag","mode":"legacy","top_n":3,"catalog_size":397,"servers":8,"errors":0,"shown":[{"h":"gitlab::create_release","s":3.0}],"deep":["gitlab::create_release"],"exact":null}"#,
        ]
        .join("\n")
    }

    #[test]
    fn chains_classes_and_t1() {
        let report = stats_report_from(&trail(), None);
        // s1: reformulated chain -> codegraph (first find SHOWED the label,
        // then was re-searched => unrecognized miss; second find won at pos 1).
        assert!(report.contains("finds=4"), "{report}");
        assert!(report.contains("calls(closed)=2"), "{report}");
        assert!(report.contains("abandoned=1"), "{report}");
        assert!(report.contains("unrecognized=1"), "{report}");
        assert!(report.contains("win_first=1.00"), "{report}");
        assert!(report.contains("REFORMULATED"), "{report}");
        assert!(report.contains("ABANDONED: create release tag"), "{report}");
        assert!(report.contains("nothing=1"), "{report}");
    }

    #[test]
    fn direct_call_is_counted_separately() {
        let line = r#"{"event":"call","ts":"2026-12-21T10:03:00.000Z","attribution":{"session_id":"s4","agent_id":"a1"},"handle":"codegraph::codegraph_explore","ok":true,"error_kind":null}"#;
        let report = stats_report_from(line, None);
        assert!(report.contains("direct_calls=1"), "{report}");
        assert!(report.contains("calls(closed)=0"), "{report}");
    }
}

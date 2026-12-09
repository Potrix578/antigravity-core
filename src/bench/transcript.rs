use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Default)]
pub struct TranscriptStats {
    pub path: String,
    pub turns: usize,
    pub tool_calls: usize,
    pub logical_actions: usize,
    pub turns_per_10_actions: f64,
    pub tool_return_bytes: usize,
    pub tool_return_bytes_per_action: f64,
    pub disk_spills: usize,
    pub gaps_over_60s: usize,
    pub cache_read_tokens: u64,
    pub total_input_tokens: u64,
    pub cache_hit_rate_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptComparison {
    pub before: TranscriptStats,
    pub after: TranscriptStats,
    pub delta_turns_per_10_actions_pct: f64,
    pub delta_bytes_per_action_pct: f64,
    pub delta_spills: isize,
    pub delta_gaps_over_60s: isize,
}

/// Offline analyzer for Antigravity `transcript.jsonl` files.
/// Counts turns, tool calls, normalized logical actions (so batched MCP calls count as N
/// actions), returned bytes, disk spills, >60 s inter-turn gaps, and prompt cache hit rate.
pub fn analyze_transcript(path: &Path) -> Result<TranscriptStats> {
    let f = std::fs::File::open(path)?;
    let reader = BufReader::new(f);
    let mut stats = TranscriptStats {
        path: path.display().to_string(),
        ..Default::default()
    };

    let mut last_ts_ms: Option<i64> = None;

    for line in reader.lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        // Track inter-turn timestamp gaps > 60s
        if let Some(ts_ms) = extract_timestamp_ms(&v) {
            if let Some(prev) = last_ts_ms {
                if ts_ms - prev > 60_000 {
                    stats.gaps_over_60s += 1;
                }
            }
            last_ts_ms = Some(ts_ms);
        }

        let role = v.get("role").and_then(|x| x.as_str()).unwrap_or("");
        let step_type = v.get("type").and_then(|x| x.as_str()).unwrap_or("");

        if role == "assistant" || step_type == "model_turn" || step_type == "llm_turn" {
            stats.turns += 1;
        }

        // Token usage accounting (when present in transcript records)
        if let Some(usage) = v.get("usage").or_else(|| v.get("tokenUsage")) {
            let cache_read = usage
                .get("cacheReadTokens")
                .or_else(|| usage.get("cache_read_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            let input_toks = usage
                .get("inputTokens")
                .or_else(|| usage.get("input_tokens"))
                .or_else(|| usage.get("promptTokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            stats.cache_read_tokens += cache_read;
            stats.total_input_tokens += input_toks + cache_read;
        }

        // Tool call accounting (both flat step format and nested `toolCalls` arrays)
        if let Some(calls) = v.get("toolCalls").and_then(|x| x.as_array()) {
            for tc in calls {
                record_tool_call(&mut stats, tc);
            }
        } else if step_type == "tool_call" || v.get("toolName").is_some() {
            record_tool_call(&mut stats, &v);
        }

        // Tool return byte volume and disk spill detection
        if role == "tool" || step_type == "tool_result" || v.get("toolResult").is_some() {
            let content = v
                .get("content")
                .or_else(|| v.get("output"))
                .or_else(|| v.get("toolResult"))
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            stats.tool_return_bytes += content.len();
            if content.contains("output.txt") || content.contains("truncated due to being too long") {
                stats.disk_spills += 1;
            }
        }
    }

    if stats.logical_actions > 0 {
        stats.turns_per_10_actions =
            (stats.turns as f64 * 10.0) / stats.logical_actions as f64;
        stats.tool_return_bytes_per_action =
            stats.tool_return_bytes as f64 / stats.logical_actions as f64;
    }
    if stats.total_input_tokens > 0 {
        stats.cache_hit_rate_pct =
            (stats.cache_read_tokens as f64 * 100.0) / stats.total_input_tokens as f64;
    }

    Ok(stats)
}

pub fn compare_transcripts(before_path: &Path, after_path: &Path) -> Result<TranscriptComparison> {
    let before = analyze_transcript(before_path)?;
    let after = analyze_transcript(after_path)?;

    let delta_turns_per_10_actions_pct = if before.turns_per_10_actions > 0.0 {
        ((after.turns_per_10_actions - before.turns_per_10_actions) / before.turns_per_10_actions)
            * 100.0
    } else {
        0.0
    };
    let delta_bytes_per_action_pct = if before.tool_return_bytes_per_action > 0.0 {
        ((after.tool_return_bytes_per_action - before.tool_return_bytes_per_action)
            / before.tool_return_bytes_per_action)
            * 100.0
    } else {
        0.0
    };

    Ok(TranscriptComparison {
        delta_spills: after.disk_spills as isize - before.disk_spills as isize,
        delta_gaps_over_60s: after.gaps_over_60s as isize - before.gaps_over_60s as isize,
        delta_turns_per_10_actions_pct,
        delta_bytes_per_action_pct,
        before,
        after,
    })
}

fn record_tool_call(stats: &mut TranscriptStats, tc: &Value) {
    stats.tool_calls += 1;
    let name = tc
        .get("name")
        .or_else(|| tc.get("toolName"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    let args = tc
        .get("arguments")
        .or_else(|| tc.get("args"))
        .unwrap_or(&Value::Null);

    let batch_size = if name.ends_with("core_search") || name.ends_with("batch_search") {
        args.get("queries")
            .and_then(|q| q.as_array())
            .map(|a| a.len())
            .unwrap_or(1)
    } else if name.ends_with("core_batch_exec") || name.ends_with("run_checks") {
        args.get("commands")
            .and_then(|c| c.as_array())
            .map(|a| a.len())
            .unwrap_or(1)
    } else if name.ends_with("core_outline") || name.ends_with("quick_outline") {
        args.get("paths")
            .and_then(|p| p.as_array())
            .map(|a| a.len())
            .unwrap_or(1)
    } else if name.ends_with("core_read_slices") || name.ends_with("read_slices") {
        let s = args.get("symbols").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
        let l = args.get("line_ranges").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0);
        (s + l).max(1)
    } else {
        1
    };

    stats.logical_actions += batch_size.max(1);
}

fn extract_timestamp_ms(v: &Value) -> Option<i64> {
    if let Some(ms) = v.get("timestampMs").or_else(|| v.get("ts_ms")).and_then(|x| x.as_i64()) {
        return Some(ms);
    }
    if let Some(iso) = v
        .get("timestamp")
        .or_else(|| v.get("ts"))
        .and_then(|x| x.as_str())
    {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

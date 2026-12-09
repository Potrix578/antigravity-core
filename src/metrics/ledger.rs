use crate::output::spill::default_cache_dir;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

/// Privacy-safe local telemetry event.
/// Intentionally stores ONLY aggregate operational counts and sizes — never file paths,
/// file contents, search patterns, command arguments, or user identifiers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricEvent {
    pub ts: String,
    pub tool: String,
    pub logical_ops: usize,
    pub duration_ms: u64,
    pub raw_bytes: usize,
    pub returned_bytes: usize,
    pub spilled: bool,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub ok: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct ToolMetrics {
    pub calls: usize,
    pub logical_ops: usize,
    pub total_duration_ms: u64,
    pub total_raw_bytes: usize,
    pub total_returned_bytes: usize,
    pub spills: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct MetricsSummary {
    pub total_calls: usize,
    pub total_logical_ops: usize,
    pub avg_ops_per_call: f64,
    pub total_duration_ms: u64,
    pub total_raw_bytes: usize,
    pub total_returned_bytes: usize,
    pub bytes_saved_inline: usize,
    pub spills: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
    pub cache_hit_rate_pct: f64,
    pub by_tool: BTreeMap<String, ToolMetrics>,
}

#[derive(Debug, Clone)]
pub struct MetricsLedger {
    enabled: bool,
    path: PathBuf,
}

impl MetricsLedger {
    pub fn from_env(disabled_by_flag: bool) -> Self {
        let env_disabled = std::env::var("AGCORE_NO_METRICS")
            .map(|v| !matches!(v.to_lowercase().as_str(), "" | "0" | "false" | "no" | "off"))
            .unwrap_or(false);
        let path = std::env::var("AGCORE_METRICS_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| default_cache_dir().join("metrics.jsonl"));
        Self {
            enabled: !disabled_by_flag && !env_disabled,
            path,
        }
    }

    pub fn with_path(path: PathBuf, enabled: bool) -> Self {
        Self { enabled, path }
    }

    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub fn record(&self, event: &MetricEvent) {
        if !self.enabled {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(line) = serde_json::to_string(event) {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
                let _ = writeln!(f, "{}", line);
            }
        }
    }

    pub fn summarize(&self, since_iso: Option<&str>) -> Result<MetricsSummary> {
        if !self.path.exists() {
            return Ok(MetricsSummary::default());
        }
        let f = std::fs::File::open(&self.path)?;
        let reader = BufReader::new(f);
        let mut summary = MetricsSummary::default();

        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<MetricEvent>(&line) else {
                continue;
            };
            if let Some(since) = since_iso {
                if ev.ts.as_str() < since {
                    continue;
                }
            }
            summary.total_calls += 1;
            summary.total_logical_ops += ev.logical_ops;
            summary.total_duration_ms += ev.duration_ms;
            summary.total_raw_bytes += ev.raw_bytes;
            summary.total_returned_bytes += ev.returned_bytes;
            if ev.spilled {
                summary.spills += 1;
            }
            summary.cache_hits += ev.cache_hits;
            summary.cache_misses += ev.cache_misses;

            let entry = summary.by_tool.entry(ev.tool).or_default();
            entry.calls += 1;
            entry.logical_ops += ev.logical_ops;
            entry.total_duration_ms += ev.duration_ms;
            entry.total_raw_bytes += ev.raw_bytes;
            entry.total_returned_bytes += ev.returned_bytes;
            if ev.spilled {
                entry.spills += 1;
            }
            if !ev.ok {
                entry.errors += 1;
            }
        }

        if summary.total_calls > 0 {
            summary.avg_ops_per_call =
                summary.total_logical_ops as f64 / summary.total_calls as f64;
        }
        summary.bytes_saved_inline = summary
            .total_raw_bytes
            .saturating_sub(summary.total_returned_bytes);
        let cache_total = summary.cache_hits + summary.cache_misses;
        if cache_total > 0 {
            summary.cache_hit_rate_pct = (summary.cache_hits as f64 * 100.0) / cache_total as f64;
        }

        Ok(summary)
    }
}

use crate::cache::WorkspaceCache;
use crate::fs::fence::display_rel_path;
use crate::fs::PathFence;
use crate::output::{enforce_budget, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES};
use crate::read::outline::extract_symbols;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

const MAX_TARGETS: usize = 30;

#[derive(Debug, Clone, Deserialize)]
pub struct ReadSlicesRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    /// Symbol specs like `"src/main.rs::run,Config"`
    #[serde(default)]
    pub symbols: Vec<String>,
    /// Line-range specs like `"src/main.rs:10-40,80-110"`
    #[serde(default)]
    pub line_ranges: Vec<String>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ReadSlicesResult {
    pub text: String,
    pub raw_bytes: usize,
    pub final_bytes: usize,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
    pub slice_count: usize,
}

pub fn run_read_slices(
    req: ReadSlicesRequest,
    fence: &PathFence,
    cache: &Arc<WorkspaceCache>,
    spill_cfg: &SpillConfig,
) -> Result<ReadSlicesResult> {
    let total_targets = req.symbols.len() + req.line_ranges.len();
    if total_targets == 0 {
        bail!("provide at least one entry in 'symbols' or 'line_ranges'");
    }
    if total_targets > MAX_TARGETS {
        bail!("at most {} combined targets supported per call", MAX_TARGETS);
    }

    let cwd = fence.resolve_cwd(req.cwd.as_deref())?;
    let mut per_file_ranges: BTreeMap<PathBuf, Vec<(usize, usize, Option<String>)>> = BTreeMap::new();
    let mut warnings: Vec<String> = Vec::new();

    // Resolve symbol specs (`path::sym1,sym2`)
    for spec in &req.symbols {
        let Some((raw_path, sym_list)) = spec.split_once("::") else {
            warnings.push(format!("invalid symbol spec '{}' (expected 'path::sym1,sym2')", spec));
            continue;
        };
        let resolved = match fence.resolve_existing(&cwd, raw_path.trim()) {
            Ok(p) => p,
            Err(e) => {
                warnings.push(format!("{}: {}", raw_path, e));
                continue;
            }
        };
        let cached = match cache.read_text(&resolved) {
            Ok(c) => c,
            Err(e) => {
                warnings.push(format!("{}: {}", raw_path, e));
                continue;
            }
        };
        let extracted = extract_symbols(&resolved, &cached.content);
        for wanted in sym_list.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let short = wanted.rsplit('.').next().unwrap_or(wanted);
            let mut found = false;
            for sym in &extracted {
                if sym.name == wanted || sym.name == short {
                    per_file_ranges.entry(resolved.clone()).or_default().push((
                        sym.start_line,
                        sym.end_line,
                        Some(format!("{} {}", sym.kind, sym.name)),
                    ));
                    found = true;
                }
            }
            if !found {
                warnings.push(format!("symbol '{}' not found in {}", wanted, raw_path));
            }
        }
    }

    // Resolve line-range specs (`path:10-40,80-110`)
    for spec in &req.line_ranges {
        let Some((raw_path, ranges_str)) = split_path_and_ranges(spec) else {
            warnings.push(format!("invalid line_range '{}' (expected 'path:start-end')", spec));
            continue;
        };
        let resolved = match fence.resolve_existing(&cwd, raw_path) {
            Ok(p) => p,
            Err(e) => {
                warnings.push(format!("{}: {}", raw_path, e));
                continue;
            }
        };
        for r in ranges_str.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if let Some((a, b)) = r.split_once('-') {
                if let (Ok(s), Ok(e)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                    let start = s.max(1);
                    let end = e.max(start);
                    per_file_ranges
                        .entry(resolved.clone())
                        .or_default()
                        .push((start, end, None));
                    continue;
                }
            } else if let Ok(single) = r.parse::<usize>() {
                let ln = single.max(1);
                per_file_ranges
                    .entry(resolved.clone())
                    .or_default()
                    .push((ln, ln, None));
                continue;
            }
            warnings.push(format!("invalid range '{}' in '{}'", r, spec));
        }
    }

    let mut sections = Vec::new();
    let mut slice_count = 0usize;
    let mut large_range_hint = false;

    for (path, ranges) in per_file_ranges {
        let rel = display_rel_path(&cwd, &path);
        let cached = match cache.read_text(&path) {
            Ok(c) => c,
            Err(e) => {
                sections.push(format!("=== {} ===\nERROR: {}", rel, e));
                continue;
            }
        };
        let lines: Vec<&str> = cached.content.lines().collect();
        let merged = merge_ranges(ranges);
        for (start, end, label) in merged {
            let s_clamped = start.min(lines.len().max(1));
            let e_clamped = end.min(lines.len());
            if e_clamped.saturating_sub(s_clamped) > 200 {
                large_range_hint = true;
            }
            slice_count += 1;
            let header = match label {
                Some(lbl) => format!("=== {} L{}-L{} ({}) ===", rel, s_clamped, e_clamped, lbl),
                None => format!("=== {} L{}-L{} ===", rel, s_clamped, e_clamped),
            };
            let mut body = Vec::new();
            if s_clamped <= e_clamped && e_clamped <= lines.len() {
                for (i, line) in lines[(s_clamped - 1)..e_clamped].iter().enumerate() {
                    body.push(format!("{}: {}", s_clamped + i, line));
                }
            }
            sections.push(format!("{}\n{}", header, body.join("\n")));
        }
    }

    if !warnings.is_empty() {
        sections.push(format!("=== Warnings ===\n{}", warnings.join("\n")));
    }
    if large_range_hint {
        sections.push(
            "[hint: for large contiguous ranges (>200 lines) or full files <=800 lines, native read_file is locally allowlisted and faster]".to_string(),
        );
    }

    let combined = sections.join("\n\n");
    let cap = req
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .clamp(1_000, 64_000);
    let outcome = enforce_budget(&combined, cap, "slices", false, spill_cfg);

    Ok(ReadSlicesResult {
        text: outcome.text,
        raw_bytes: outcome.raw_bytes,
        final_bytes: outcome.final_bytes,
        truncated: outcome.truncated,
        spill_path: outcome.spill_path,
        slice_count,
    })
}

/// Split `"C:\foo\bar.rs:10-20"` or `"src/a.rs:10-20"` cleanly even with Windows drive letters.
fn split_path_and_ranges(spec: &str) -> Option<(&str, &str)> {
    let idx = spec.rfind(':')?;
    if idx == 0 || (idx == 1 && spec.as_bytes()[0].is_ascii_alphabetic()) {
        return None;
    }
    let path = spec[..idx].trim();
    let ranges = spec[idx + 1..].trim();
    if path.is_empty() || ranges.is_empty() {
        return None;
    }
    Some((path, ranges))
}

fn merge_ranges(
    mut ranges: Vec<(usize, usize, Option<String>)>,
) -> Vec<(usize, usize, Option<String>)> {
    ranges.sort_by_key(|(s, e, _)| (*s, *e));
    let mut out: Vec<(usize, usize, Option<String>)> = Vec::new();
    for (s, e, lbl) in ranges {
        if let Some(last) = out.last_mut() {
            if s <= last.1 + 1 {
                if e > last.1 {
                    last.1 = e;
                }
                if last.2.is_none() {
                    last.2 = lbl;
                }
                continue;
            }
        }
        out.push((s, e, lbl));
    }
    out
}

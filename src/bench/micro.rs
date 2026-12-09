use crate::cache::WorkspaceCache;
use crate::exec::{run_batch_exec, BatchExecRequest, BatchOutputMode, ExecJob};
use crate::fs::PathFence;
use crate::output::{enforce_budget, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES};
use crate::read::{run_outline, run_read_slices, OutlineMode, OutlineRequest, ReadSlicesRequest};
use crate::search::{run_batch_search, SearchOutputMode, SearchQuery, SearchQueryType, SearchRequest};
use crate::snapshot::build_workspace_snapshot;
use anyhow::Result;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub search_baseline_ms: u64,
    pub search_core_cold_ms: u64,
    pub search_core_warm_ms: u64,
    pub search_speedup_warm: f64,
    pub search_inline_bytes: usize,
    pub search_warm_cache_hits: usize,

    pub read_full_bytes: usize,
    pub read_selective_bytes: usize,
    pub read_byte_reduction_pct: f64,
    pub read_target_recall_ok: bool,

    pub exec_baseline_ms: u64,
    pub exec_core_ms: u64,
    pub exec_speedup: f64,
    pub exec_inline_bytes: usize,

    pub fold_raw_bytes: usize,
    pub fold_inline_bytes: usize,
    pub fold_root_cause_retained: bool,
    pub fold_summary_retained: bool,
    pub fold_spill_exact_match: bool,

    pub snapshot_ms: u64,
    pub snapshot_bytes: usize,
}

/// Run reproducible before/after benchmarks comparing stock serial shell/full-read baselines
/// against ANTIGRAVITY CORE's native Rust engines.
pub async fn run_micro_benchmarks(custom_workspace: Option<&Path>) -> Result<BenchReport> {
    let owned_tmp: Option<PathBuf>;
    let workspace = if let Some(w) = custom_workspace {
        owned_tmp = None;
        w.to_path_buf()
    } else {
        let dir = std::env::temp_dir().join(format!("agcore-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        generate_synthetic_workspace(&dir)?;
        owned_tmp = Some(dir.clone());
        dir
    };

    let fence = PathFence::new(Some(workspace.clone()))?;
    let cache = WorkspaceCache::new(true, 64 * 1024 * 1024);
    let spill_dir = std::env::temp_dir().join(format!("agcore-bench-spills-{}", std::process::id()));
    let spill_cfg = SpillConfig {
        enabled: true,
        dir: spill_dir.clone(),
    };

    // Track 1: 6-query search (Baseline: 6 serial shell searches vs. 1 core_search cold + warm)
    let patterns = [
        "token_budget_guard",
        "dispatch_worker_pool",
        "validate_schema_flat",
        "compute_prefix_hash",
        "hydrate_symbol_table",
        "flush_metrics_ledger",
    ];
    let t0 = Instant::now();
    for pat in &patterns {
        run_baseline_shell_search(&workspace, pat);
    }
    let search_baseline_ms = t0.elapsed().as_millis().max(1) as u64;

    let make_search_req = || SearchRequest {
        cwd: Some(workspace.to_string_lossy().into_owned()),
        queries: patterns
            .iter()
            .map(|p| SearchQuery {
                query_type: SearchQueryType::Text,
                pattern: (*p).to_string(),
                path: None,
                glob: None,
                output_mode: Some(SearchOutputMode::Count),
                case_sensitive: Some(true),
                context_lines: None,
                enclosing_symbol: None,
                max_results: Some(20),
            })
            .collect(),
        max_output_bytes: Some(DEFAULT_MAX_OUTPUT_BYTES),
    };

    let t1 = Instant::now();
    let cold_res = run_batch_search(make_search_req(), &fence, &cache, &spill_cfg).await?;
    let search_core_cold_ms = t1.elapsed().as_millis().max(1) as u64;

    let t2 = Instant::now();
    let warm_res = run_batch_search(make_search_req(), &fence, &cache, &spill_cfg).await?;
    let search_core_warm_ms = t2.elapsed().as_millis().max(1) as u64;
    let search_speedup_warm = search_baseline_ms as f64 / search_core_warm_ms as f64;

    // Track 2: Selective reading (>1,000-line file: full read vs outline + slice)
    let large_file = workspace.join("src").join("large_engine.rs");
    let read_full_bytes = if large_file.is_file() {
        std::fs::metadata(&large_file)?.len() as usize
    } else {
        0
    };
    let (read_selective_bytes, read_target_recall_ok) = if large_file.is_file() {
        let out_res = run_outline(
            OutlineRequest {
                cwd: Some(workspace.to_string_lossy().into_owned()),
                paths: vec!["src/large_engine.rs".to_string()],
                mode: Some(OutlineMode::Outline),
                max_output_bytes: Some(DEFAULT_MAX_OUTPUT_BYTES),
            },
            &fence,
            &cache,
            &spill_cfg,
        )?;
        let slice_res = run_read_slices(
            ReadSlicesRequest {
                cwd: Some(workspace.to_string_lossy().into_owned()),
                symbols: vec!["src/large_engine.rs::critical_target_handler".to_string()],
                line_ranges: vec![],
                max_output_bytes: Some(DEFAULT_MAX_OUTPUT_BYTES),
            },
            &fence,
            &cache,
            &spill_cfg,
        )?;
        let recall = slice_res.text.contains("CRITICAL_SENTINEL_42");
        (out_res.final_bytes + slice_res.final_bytes, recall)
    } else {
        (0, true)
    };
    let read_byte_reduction_pct = if read_full_bytes > 0 {
        (1.0 - (read_selective_bytes as f64 / read_full_bytes as f64)) * 100.0
    } else {
        0.0
    };

    // Track 3: Batch verification (4 serial PowerShell/shell calls vs 1 core_batch_exec)
    let cmds = ["echo check-1", "echo check-2", "echo check-3", "echo check-4"];
    let t3 = Instant::now();
    for c in &cmds {
        run_baseline_shell_cmd(&workspace, c);
    }
    let exec_baseline_ms = t3.elapsed().as_millis().max(1) as u64;

    let t4 = Instant::now();
    let exec_res = run_batch_exec(
        BatchExecRequest {
            cwd: Some(workspace.to_string_lossy().into_owned()),
            commands: cmds
                .iter()
                .enumerate()
                .map(|(i, c)| ExecJob {
                    id: Some(format!("c{}", i + 1)),
                    command: (*c).to_string(),
                    cwd: None,
                    after: vec![],
                    timeout_sec: Some(15),
                })
                .collect(),
            concurrency: Some(4),
            timeout_sec: Some(15),
            output_mode: Some(BatchOutputMode::Compact),
            fail_fast: Some(false),
            max_output_bytes: Some(DEFAULT_MAX_OUTPUT_BYTES),
        },
        &fence,
        &spill_cfg,
    )
    .await?;
    let exec_core_ms = t4.elapsed().as_millis().max(1) as u64;
    let exec_speedup = exec_baseline_ms as f64 / exec_core_ms as f64;

    // Track 4: 50 KB noisy log with buried root cause + final summary
    let mut big_log = String::with_capacity(55_000);
    for i in 1..=1200 {
        if i == 15 {
            big_log.push_str("error[E0308]: ROOT_CAUSE_MISMATCH expected u64, found &str at src/lib.rs:42\n");
        } else if i == 1200 {
            big_log.push_str("test result: FAILED. 0 passed; 1 failed; FINAL_SUMMARY_TOKEN\n");
        } else {
            big_log.push_str(&format!(
                "[info] step {:04} compiling module_artifact_padding_text_0123456789abcdef\n",
                i
            ));
        }
    }
    let folded = enforce_budget(&big_log, DEFAULT_MAX_OUTPUT_BYTES, "bench_fold", true, &spill_cfg);
    let fold_root_cause_retained = folded.text.contains("ROOT_CAUSE_MISMATCH");
    let fold_summary_retained = folded.text.contains("FINAL_SUMMARY_TOKEN");
    let fold_spill_exact_match = folded
        .spill_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s == big_log)
        .unwrap_or(false);

    // Track 5: SessionStart snapshot latency & size
    let t5 = Instant::now();
    let snap = build_workspace_snapshot(&workspace).unwrap_or_default();
    let snapshot_ms = t5.elapsed().as_millis() as u64;

    if let Some(tmp) = owned_tmp {
        let _ = std::fs::remove_dir_all(tmp);
    }
    let _ = std::fs::remove_dir_all(&spill_dir);

    Ok(BenchReport {
        search_baseline_ms,
        search_core_cold_ms,
        search_core_warm_ms,
        search_speedup_warm,
        search_inline_bytes: cold_res.final_bytes.max(warm_res.final_bytes),
        search_warm_cache_hits: warm_res.cache_hits,
        read_full_bytes,
        read_selective_bytes,
        read_byte_reduction_pct,
        read_target_recall_ok,
        exec_baseline_ms,
        exec_core_ms,
        exec_speedup,
        exec_inline_bytes: exec_res.final_bytes,
        fold_raw_bytes: folded.raw_bytes,
        fold_inline_bytes: folded.final_bytes,
        fold_root_cause_retained,
        fold_summary_retained,
        fold_spill_exact_match,
        snapshot_ms,
        snapshot_bytes: snap.len(),
    })
}

fn generate_synthetic_workspace(root: &Path) -> Result<()> {
    let src = root.join("src");
    std::fs::create_dir_all(&src)?;
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"bench_fixture\"\nversion = \"0.1.0\"\n")?;

    let markers = [
        "token_budget_guard",
        "dispatch_worker_pool",
        "validate_schema_flat",
        "compute_prefix_hash",
        "hydrate_symbol_table",
        "flush_metrics_ledger",
    ];
    for i in 0..150 {
        let mut content = format!("// Synthetic fixture module {}\n", i);
        for j in 0..25 {
            content.push_str(&format!(
                "pub fn helper_{}_{}(x: usize) -> usize {{ x + {} }}\n",
                i, j, j
            ));
        }
        if i % 15 == 0 {
            let m = markers[(i / 15) % markers.len()];
            content.push_str(&format!("pub fn {}() -> bool {{ true }}\n", m));
        }
        std::fs::write(src.join(format!("mod_{:03}.rs", i)), content)?;
    }

    // Generate a >1,100-line Rust file for selective reading benchmark
    let mut large = String::with_capacity(60_000);
    for i in 0..180 {
        large.push_str(&format!(
            "pub fn routine_{:03}(input: usize) -> usize {{\n    let a = input + {};\n    let b = a * 2;\n    let c = b.saturating_sub(1);\n    c + {}\n}}\n\n",
            i, i, i % 7
        ));
    }
    large.push_str(
        "pub fn critical_target_handler(seed: u64) -> &'static str {\n    let _check = seed + 42;\n    \"CRITICAL_SENTINEL_42\"\n}\n\n",
    );
    for i in 180..220 {
        large.push_str(&format!(
            "pub fn trailing_{:03}(v: usize) -> usize {{\n    v + {}\n}}\n\n",
            i, i
        ));
    }
    std::fs::write(src.join("large_engine.rs"), large)?;
    Ok(())
}

fn run_baseline_shell_search(cwd: &Path, pattern: &str) {
    #[cfg(windows)]
    {
        let _ = Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "(Get-ChildItem -Recurse -File src | Select-String -SimpleMatch '{}').Count",
                    pattern
                ),
            ])
            .current_dir(cwd)
            .output();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("sh")
            .args(["-c", &format!("grep -rnF '{}' src | wc -l", pattern)])
            .current_dir(cwd)
            .output();
    }
}

fn run_baseline_shell_cmd(cwd: &Path, cmd: &str) {
    #[cfg(windows)]
    {
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-Command", cmd])
            .current_dir(cwd)
            .output();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("sh")
            .args(["-c", cmd])
            .current_dir(cwd)
            .output();
    }
}

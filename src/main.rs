use antigravity_core::bench::{analyze_transcript, compare_transcripts, run_micro_benchmarks};
use antigravity_core::cache::WorkspaceCache;
use antigravity_core::exec::{run_batch_exec, BatchExecRequest, BatchOutputMode, ExecJob};
use antigravity_core::fs::PathFence;
use antigravity_core::install::{install_plugin, uninstall_plugin, InstallOptions};
use antigravity_core::mcp::{McpConfig, McpServer, SchemaCompat, ALL_TOOL_NAMES};
use antigravity_core::metrics::{MetricEvent, MetricsLedger};
use antigravity_core::output::SpillConfig;
use antigravity_core::read::{run_outline, run_read_slices, OutlineMode, OutlineRequest, ReadSlicesRequest};
use antigravity_core::search::{run_batch_search, SearchOutputMode, SearchQuery, SearchQueryType, SearchRequest};
use antigravity_core::snapshot::run_session_start_hook;
use antigravity_core::ui::serve_dashboard;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::Read;
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "agcore",
    version,
    about = "ANTIGRAVITY CORE — Original Rust MCP optimization engine for Google Antigravity"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Debug, ValueEnum)]
enum CliSchemaCompat {
    Standard,
    Minimal,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the stdio JSON-RPC 2.0 MCP server.
    Mcp {
        /// Restrict file/search/cwd operations to this workspace root directory.
        #[arg(long, env = "AGCORE_ROOT")]
        root: Option<PathBuf>,
        /// Comma-separated subset of tools to expose (default: all 4).
        #[arg(long, env = "AGCORE_TOOLS")]
        tools: Option<String>,
        /// Schema compatibility profile (standard or minimal).
        #[arg(long, value_enum, default_value_t = CliSchemaCompat::Standard)]
        schema_compat: CliSchemaCompat,
        /// Disable the in-memory workspace file cache.
        #[arg(long)]
        no_cache: bool,
        /// Disable local privacy-safe metrics recording.
        #[arg(long)]
        no_metrics: bool,
    },
    /// Run the fail-open Antigravity SessionStart workspace snapshot hook (reads JSON on stdin).
    Snapshot,
    /// Display local privacy-safe usage metrics from metrics.jsonl.
    Metrics {
        /// Only include events at or after this RFC3339 timestamp.
        #[arg(long)]
        since: Option<String>,
        /// Output raw JSON summary.
        #[arg(long)]
        json: bool,
    },
    /// Run reproducible before/after microbenchmarks.
    Bench {
        /// Optional workspace path to benchmark against (defaults to synthetic workspace).
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Output JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Offline Antigravity transcript.jsonl analyzer and before/after comparator.
    Analyze {
        /// Single transcript.jsonl file to analyze.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Baseline transcript.jsonl for A/B comparison.
        #[arg(long)]
        before: Option<PathBuf>,
        /// Post-optimization transcript.jsonl for A/B comparison.
        #[arg(long)]
        after: Option<PathBuf>,
        /// Output JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Run live MCP handshake, schema lint (0 anyOf/oneOf), and snapshot health checks.
    Doctor,
    /// Install or update ANTIGRAVITY CORE as a Google Antigravity plugin.
    Install {
        /// Preview install target without writing files.
        #[arg(long)]
        dry_run: bool,
        /// Install scoped to a single repository (<project>/.agents/plugins/antigravity-core).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Comma-separated subset of MCP tools to expose.
        #[arg(long)]
        tools: Option<String>,
        /// Register MCP tools as lazy-loaded instead of eager.
        #[arg(long)]
        lazy: bool,
    },
    /// Cleanly uninstall the ANTIGRAVITY CORE Antigravity plugin.
    Uninstall {
        /// Preview removal without deleting files.
        #[arg(long)]
        dry_run: bool,
        /// Uninstall from a single repository (<project>/.agents/plugins/antigravity-core).
        #[arg(long)]
        project: Option<PathBuf>,
    },
    /// Launch the 100% local loopback (127.0.0.1) metrics dashboard.
    Ui {
        /// Local port to bind on 127.0.0.1 (0 picks a free port).
        #[arg(long, default_value_t = 47832)]
        port: u16,
        /// Do not auto-open the system browser.
        #[arg(long)]
        no_open: bool,
    },
    /// Direct CLI parity mode for subagents or swarm workers without mounted MCP.
    Cli {
        #[command(subcommand)]
        action: DirectCli,
    },
}

#[derive(Subcommand, Debug)]
enum DirectCli {
    Search {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        text: Vec<String>,
        #[arg(long)]
        regex: Vec<String>,
        #[arg(long)]
        symbol: Vec<String>,
        #[arg(long)]
        glob: Vec<String>,
        #[arg(long)]
        git: Vec<String>,
    },
    Outline {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        skeleton: bool,
        paths: Vec<String>,
    },
    Slice {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        symbol: Vec<String>,
        #[arg(long)]
        range: Vec<String>,
    },
    Exec {
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        full: bool,
        commands: Vec<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Mcp {
            root,
            tools,
            schema_compat,
            no_cache,
            no_metrics,
        } => {
            let fence = PathFence::new(root)?;
            let cache = if no_cache {
                WorkspaceCache::new(false, 64 * 1024 * 1024)
            } else {
                WorkspaceCache::from_env()
            };
            let enabled_tools = parse_tools_filter(tools.as_deref())?;
            let compat = match schema_compat {
                CliSchemaCompat::Standard => SchemaCompat::Standard,
                CliSchemaCompat::Minimal => SchemaCompat::Minimal,
            };
            let server = McpServer::new(McpConfig {
                fence,
                cache,
                spill: SpillConfig::default(),
                metrics: MetricsLedger::from_env(no_metrics),
                enabled_tools,
                schema_compat: compat,
            });
            server.run_stdio().await?;
        }

        Commands::Snapshot => {
            let mut buf = String::new();
            let _ = std::io::stdin().read_to_string(&mut buf);
            let out = run_session_start_hook(&buf);
            println!("{}", out);
        }

        Commands::Metrics { since, json: as_json } => {
            let ledger = MetricsLedger::from_env(false);
            let summary = ledger.summarize(since.as_deref())?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("ANTIGRAVITY CORE — Local Usage Metrics ({})", ledger.path().display());
                println!(
                    "  Calls: {} | Logical ops: {} ({:.2} ops/call)",
                    summary.total_calls, summary.total_logical_ops, summary.avg_ops_per_call
                );
                println!(
                    "  Duration: {} ms | Raw: {} B -> Returned: {} B (saved inline: {} B) | Spills: {}",
                    summary.total_duration_ms,
                    summary.total_raw_bytes,
                    summary.total_returned_bytes,
                    summary.bytes_saved_inline,
                    summary.spills
                );
                println!(
                    "  Cache: {} hits / {} misses ({:.1}% hit rate)",
                    summary.cache_hits, summary.cache_misses, summary.cache_hit_rate_pct
                );
                for (tool, tm) in &summary.by_tool {
                    println!(
                        "  - {:<18} calls={:<4} ops={:<4} ms={:<6} raw={}B ret={}B spills={} errs={}",
                        tool,
                        tm.calls,
                        tm.logical_ops,
                        tm.total_duration_ms,
                        tm.total_raw_bytes,
                        tm.total_returned_bytes,
                        tm.spills,
                        tm.errors
                    );
                }
            }
        }

        Commands::Bench {
            workspace,
            json: as_json,
        } => {
            let report = run_micro_benchmarks(workspace.as_deref()).await?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("ANTIGRAVITY CORE — Before/After Microbenchmark Report");
                println!(
                    "  [1] 6-Query Search     : baseline={}ms -> core cold={}ms, warm={}ms ({:.1}x faster, {} cache hits, {}B inline)",
                    report.search_baseline_ms,
                    report.search_core_cold_ms,
                    report.search_core_warm_ms,
                    report.search_speedup_warm,
                    report.search_warm_cache_hits,
                    report.search_inline_bytes
                );
                println!(
                    "  [2] Selective Reading  : full={}B -> outline+slice={}B ({:.1}% reduction, recall={})",
                    report.read_full_bytes,
                    report.read_selective_bytes,
                    report.read_byte_reduction_pct,
                    report.read_target_recall_ok
                );
                println!(
                    "  [3] 4-Job Batch Exec   : baseline={}ms -> core={}ms ({:.1}x faster, {}B inline)",
                    report.exec_baseline_ms,
                    report.exec_core_ms,
                    report.exec_speedup,
                    report.exec_inline_bytes
                );
                println!(
                    "  [4] 50KB Failure Fold  : raw={}B -> inline={}B (root_cause={}, summary={}, spill_exact={})",
                    report.fold_raw_bytes,
                    report.fold_inline_bytes,
                    report.fold_root_cause_retained,
                    report.fold_summary_retained,
                    report.fold_spill_exact_match
                );
                println!(
                    "  [5] SessionStart Hook  : {}ms ({}B <= 1500B)",
                    report.snapshot_ms, report.snapshot_bytes
                );
            }
        }

        Commands::Analyze {
            file,
            before,
            after,
            json: as_json,
        } => match (file, before, after) {
            (Some(f), None, None) => {
                let s = analyze_transcript(&f)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&s)?);
                } else {
                    println!("Transcript: {}", s.path);
                    println!(
                        "  Turns: {} | Tool calls: {} | Logical actions: {} ({:.2} turns / 10 actions)",
                        s.turns, s.tool_calls, s.logical_actions, s.turns_per_10_actions
                    );
                    println!(
                        "  Returned bytes: {} ({:.1} B/action) | Spills: {} | >60s gaps: {} | Cache hit: {:.1}%",
                        s.tool_return_bytes,
                        s.tool_return_bytes_per_action,
                        s.disk_spills,
                        s.gaps_over_60s,
                        s.cache_hit_rate_pct
                    );
                }
            }
            (None, Some(b), Some(a)) => {
                let cmp = compare_transcripts(&b, &a)?;
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&cmp)?);
                } else {
                    println!("ANTIGRAVITY CORE — Offline Transcript A/B Comparison");
                    println!(
                        "  Turns / 10 actions : {:.2} -> {:.2} ({:+.1}%)",
                        cmp.before.turns_per_10_actions,
                        cmp.after.turns_per_10_actions,
                        cmp.delta_turns_per_10_actions_pct
                    );
                    println!(
                        "  Bytes / action     : {:.1} B -> {:.1} B ({:+.1}%)",
                        cmp.before.tool_return_bytes_per_action,
                        cmp.after.tool_return_bytes_per_action,
                        cmp.delta_bytes_per_action_pct
                    );
                    println!(
                        "  Disk spills        : {} -> {} ({:+})",
                        cmp.before.disk_spills, cmp.after.disk_spills, cmp.delta_spills
                    );
                    println!(
                        "  >60s inter-turn gap: {} -> {} ({:+})",
                        cmp.before.gaps_over_60s, cmp.after.gaps_over_60s, cmp.delta_gaps_over_60s
                    );
                }
            }
            _ => bail!("provide either --file <path> OR both --before <path> and --after <path>"),
        },

        Commands::Doctor => {
            run_doctor().await?;
        }

        Commands::Install {
            dry_run,
            project,
            tools,
            lazy,
        } => {
            let tools_vec = tools.map(|s| {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            });
            let report = install_plugin(&InstallOptions {
                project_dir: project,
                dry_run,
                lazy,
                tools: tools_vec,
            })?;
            if report.dry_run {
                println!("[dry-run] Would install ANTIGRAVITY CORE to: {}", report.target_dir.display());
                println!("  Binary: {}", report.binary_path.display());
                if report.backed_up_mcp_config {
                    println!("  Existing mcp_config.json would be backed up to mcp_config.json.bak");
                }
            } else {
                println!("Installed ANTIGRAVITY CORE to: {}", report.target_dir.display());
                println!("  Binary: {}", report.binary_path.display());
                if report.backed_up_mcp_config {
                    println!("  Backup: mcp_config.json.bak created");
                }
                println!("  Start a new Antigravity session to activate the updated plugin.");
            }
        }

        Commands::Uninstall { dry_run, project } => {
            let (dir, existed) = uninstall_plugin(project.as_deref(), dry_run)?;
            if !existed {
                println!("ANTIGRAVITY CORE is not installed at: {}", dir.display());
            } else if dry_run {
                println!("[dry-run] Would remove: {}", dir.display());
            } else {
                println!("Removed ANTIGRAVITY CORE from: {}", dir.display());
            }
        }

        Commands::Ui { port, no_open } => {
            let ledger = MetricsLedger::from_env(false);
            serve_dashboard(port, ledger, !no_open).await?;
        }

        Commands::Cli { action } => {
            run_direct_cli(action).await?;
        }
    }

    Ok(())
}

fn parse_tools_filter(raw: Option<&str>) -> Result<Option<HashSet<String>>> {
    let Some(s) = raw else { return Ok(None) };
    let set: HashSet<String> = s
        .split(',')
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect();
    if set.is_empty() {
        return Ok(None);
    }
    for t in &set {
        if !ALL_TOOL_NAMES.contains(&t.as_str()) {
            bail!(
                "unknown tool '{}' in --tools (valid: {})",
                t,
                ALL_TOOL_NAMES.join(", ")
            );
        }
    }
    Ok(Some(set))
}

async fn run_doctor() -> Result<()> {
    let server = McpServer::new(McpConfig {
        fence: PathFence::unrestricted(),
        cache: WorkspaceCache::from_env(),
        spill: SpillConfig::default(),
        metrics: MetricsLedger::from_env(true),
        enabled_tools: None,
        schema_compat: SchemaCompat::Standard,
    });

    let init_resp = server
        .handle_raw_line(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}})
                .to_string(),
        )
        .await
        .expect("init response");
    let list_resp = server
        .handle_raw_line(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string())
        .await
        .expect("list response");

    let tools = list_resp
        .pointer("/result/tools")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let list_str = serde_json::to_string(&tools)?;
    let has_forbidden =
        list_str.contains("\"anyOf\"") || list_str.contains("\"oneOf\"") || list_str.contains("\"$ref\"");

    let cwd = std::env::current_dir()?;
    let snap_t0 = std::time::Instant::now();
    let snap_out = run_session_start_hook(&json!({"cwd": cwd}).to_string());
    let snap_ms = snap_t0.elapsed().as_millis();

    println!("ANTIGRAVITY CORE Doctor");
    println!(
        "  MCP initialize : OK ({})",
        init_resp
            .pointer("/result/serverInfo/version")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    );
    println!(
        "  MCP tools/list : {} tools ({} B total) | forbidden schema keywords (anyOf/oneOf/$ref): {}",
        tools.len(),
        list_str.len(),
        if has_forbidden { "FOUND (FAIL)" } else { "0 (OK)" }
    );
    println!(
        "  SessionStart   : {} ms ({} B JSON)",
        snap_ms,
        snap_out.len()
    );
    if has_forbidden || tools.len() != 4 {
        bail!("doctor failed schema invariants");
    }
    Ok(())
}

async fn run_direct_cli(action: DirectCli) -> Result<()> {
    let fence = PathFence::unrestricted();
    let cache = WorkspaceCache::from_env();
    let spill = SpillConfig::default();
    let metrics = MetricsLedger::from_env(false);
    let started = std::time::Instant::now();

    match action {
        DirectCli::Search {
            cwd,
            path,
            text,
            regex,
            symbol,
            glob,
            git,
        } => {
            let mut queries = Vec::new();
            for p in text {
                queries.push(SearchQuery {
                    query_type: SearchQueryType::Text,
                    pattern: p,
                    path: path.clone(),
                    glob: None,
                    output_mode: Some(SearchOutputMode::Content),
                    case_sensitive: Some(true),
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                });
            }
            for p in regex {
                queries.push(SearchQuery {
                    query_type: SearchQueryType::Regex,
                    pattern: p,
                    path: path.clone(),
                    glob: None,
                    output_mode: Some(SearchOutputMode::Content),
                    case_sensitive: Some(true),
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                });
            }
            for p in symbol {
                queries.push(SearchQuery {
                    query_type: SearchQueryType::Symbol,
                    pattern: p,
                    path: path.clone(),
                    glob: None,
                    output_mode: Some(SearchOutputMode::Content),
                    case_sensitive: Some(true),
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                });
            }
            for p in glob {
                queries.push(SearchQuery {
                    query_type: SearchQueryType::Glob,
                    pattern: p,
                    path: path.clone(),
                    glob: None,
                    output_mode: None,
                    case_sensitive: None,
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                });
            }
            for p in git {
                queries.push(SearchQuery {
                    query_type: SearchQueryType::GitReadonly,
                    pattern: p,
                    path: path.clone(),
                    glob: None,
                    output_mode: None,
                    case_sensitive: None,
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                });
            }
            let res = run_batch_search(
                SearchRequest {
                    cwd,
                    queries,
                    max_output_bytes: None,
                },
                &fence,
                &cache,
                &spill,
            )
            .await?;
            metrics.record(&MetricEvent {
                ts: chrono::Utc::now().to_rfc3339(),
                tool: "core_search".to_string(),
                logical_ops: res.query_count,
                duration_ms: started.elapsed().as_millis() as u64,
                raw_bytes: res.raw_bytes,
                returned_bytes: res.final_bytes,
                spilled: res.spill_path.is_some(),
                cache_hits: res.cache_hits,
                cache_misses: res.cache_misses,
                ok: true,
            });
            println!("{}", res.text);
        }
        DirectCli::Outline {
            cwd,
            skeleton,
            paths,
        } => {
            let res = run_outline(
                OutlineRequest {
                    cwd,
                    paths,
                    mode: Some(if skeleton {
                        OutlineMode::Skeleton
                    } else {
                        OutlineMode::Outline
                    }),
                    max_output_bytes: None,
                },
                &fence,
                &cache,
                &spill,
            )?;
            metrics.record(&MetricEvent {
                ts: chrono::Utc::now().to_rfc3339(),
                tool: "core_outline".to_string(),
                logical_ops: res.file_count,
                duration_ms: started.elapsed().as_millis() as u64,
                raw_bytes: res.raw_bytes,
                returned_bytes: res.final_bytes,
                spilled: res.spill_path.is_some(),
                cache_hits: 0,
                cache_misses: 0,
                ok: true,
            });
            println!("{}", res.text);
        }
        DirectCli::Slice { cwd, symbol, range } => {
            let res = run_read_slices(
                ReadSlicesRequest {
                    cwd,
                    symbols: symbol,
                    line_ranges: range,
                    max_output_bytes: None,
                },
                &fence,
                &cache,
                &spill,
            )?;
            metrics.record(&MetricEvent {
                ts: chrono::Utc::now().to_rfc3339(),
                tool: "core_read_slices".to_string(),
                logical_ops: res.slice_count.max(1),
                duration_ms: started.elapsed().as_millis() as u64,
                raw_bytes: res.raw_bytes,
                returned_bytes: res.final_bytes,
                spilled: res.spill_path.is_some(),
                cache_hits: 0,
                cache_misses: 0,
                ok: true,
            });
            println!("{}", res.text);
        }
        DirectCli::Exec {
            cwd,
            full,
            commands,
        } => {
            let jobs = commands
                .into_iter()
                .map(|c| ExecJob {
                    id: None,
                    command: c,
                    cwd: None,
                    after: vec![],
                    timeout_sec: None,
                })
                .collect();
            let res = run_batch_exec(
                BatchExecRequest {
                    cwd,
                    commands: jobs,
                    concurrency: None,
                    timeout_sec: None,
                    output_mode: Some(if full {
                        BatchOutputMode::Full
                    } else {
                        BatchOutputMode::Compact
                    }),
                    fail_fast: None,
                    max_output_bytes: None,
                },
                &fence,
                &spill,
            )
            .await?;
            metrics.record(&MetricEvent {
                ts: chrono::Utc::now().to_rfc3339(),
                tool: "core_batch_exec".to_string(),
                logical_ops: res.job_count,
                duration_ms: started.elapsed().as_millis() as u64,
                raw_bytes: res.raw_bytes,
                returned_bytes: res.final_bytes,
                spilled: res.spill_path.is_some(),
                cache_hits: 0,
                cache_misses: 0,
                ok: res.failed == 0,
            });
            println!("{}", res.text);
        }
    }
    Ok(())
}

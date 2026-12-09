use antigravity_core::bench::{analyze_transcript, compare_transcripts};
use antigravity_core::cache::WorkspaceCache;
use antigravity_core::exec::{run_batch_exec, BatchExecRequest, BatchOutputMode, ExecJob};
use antigravity_core::fs::PathFence;
use antigravity_core::mcp::{McpConfig, McpServer, SchemaCompat, ALL_TOOL_NAMES};
use antigravity_core::metrics::MetricsLedger;
use antigravity_core::output::{enforce_budget, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES};
use antigravity_core::read::{run_outline, run_read_slices, OutlineMode, OutlineRequest, ReadSlicesRequest};
use antigravity_core::search::{
    run_batch_search, validate_readonly_git_args, SearchOutputMode, SearchQuery, SearchQueryType,
    SearchRequest,
};
use antigravity_core::snapshot::run_session_start_hook;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Instant;
use tempfile::TempDir;

#[tokio::test]
async fn test_mcp_protocol_schema_invariants_and_tool_summary() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("hello.rs"), "pub fn greet() -> &'static str { \"hi\" }\n").unwrap();

    let metrics_path = tmp.path().join("metrics.jsonl");
    let server = McpServer::new(McpConfig {
        fence: PathFence::new(Some(tmp.path().to_path_buf())).unwrap(),
        cache: WorkspaceCache::new(true, 16 * 1024 * 1024),
        spill: SpillConfig {
            enabled: true,
            dir: tmp.path().join("spills"),
        },
        metrics: MetricsLedger::with_path(metrics_path.clone(), true),
        enabled_tools: None,
        schema_compat: SchemaCompat::Standard,
    });

    // 1. Initialize
    let init = server
        .handle_raw_line(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05"}}).to_string())
        .await
        .unwrap();
    assert_eq!(init.pointer("/result/serverInfo/name").and_then(Value::as_str), Some("antigravity-core"));

    // 2. tools/list — exact 4 tools in deterministic order, 0 anyOf/oneOf/$ref, <= 1,400B each
    let list = server
        .handle_raw_line(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string())
        .await
        .unwrap();
    let tools = list.pointer("/result/tools").and_then(Value::as_array).unwrap();
    assert_eq!(tools.len(), 4);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ALL_TOOL_NAMES);

    for t in tools {
        let s = serde_json::to_string(t).unwrap();
        assert!(!s.contains("\"anyOf\""), "forbidden anyOf in {}", s);
        assert!(!s.contains("\"oneOf\""), "forbidden oneOf in {}", s);
        assert!(!s.contains("\"$ref\""), "forbidden $ref in {}", s);
        assert!(s.len() <= 1_400, "tool schema too large ({}B): {}", s.len(), t["name"]);
    }

    // 3. Eager-mode `toolSummary` extra field accepted cleanly
    let call = server
        .handle_raw_line(
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "core_search",
                    "arguments": {
                        "toolSummary": "Search for greet function",
                        "queries": [{ "type": "symbol", "pattern": "greet" }]
                    }
                }
            })
            .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(call.pointer("/result/isError").and_then(Value::as_bool), Some(false));
    let text = call.pointer("/result/content/0/text").and_then(Value::as_str).unwrap();
    assert!(text.contains("hello.rs:1: pub fn greet()"));

    // 4. Privacy check on metrics.jsonl: zero file contents, zero search patterns, zero paths
    let raw_metrics = std::fs::read_to_string(&metrics_path).unwrap();
    assert!(!raw_metrics.contains("greet"));
    assert!(!raw_metrics.contains("hello.rs"));
    assert!(raw_metrics.contains("core_search"));

    // 5. Minimal schema compat & tool subsetting
    let subset_server = McpServer::new(McpConfig {
        fence: PathFence::unrestricted(),
        cache: WorkspaceCache::new(false, 4 * 1024 * 1024),
        spill: SpillConfig { enabled: false, dir: tmp.path().to_path_buf() },
        metrics: MetricsLedger::with_path(metrics_path, false),
        enabled_tools: Some(HashSet::from(["core_search".to_string(), "core_outline".to_string()])),
        schema_compat: SchemaCompat::Minimal,
    });
    let defs = subset_server.tool_definitions();
    assert_eq!(defs.len(), 2);
    let defs_str = serde_json::to_string(&defs).unwrap();
    assert!(!defs_str.contains("\"minimum\""));
    assert!(!defs_str.contains("\"maxItems\""));
}

#[test]
fn test_utf8_budget_and_head_tail_failure_folding_with_exact_spill() {
    let tmp = TempDir::new().unwrap();
    let spill_cfg = SpillConfig {
        enabled: true,
        dir: tmp.path().join("spills"),
    };

    // Multi-byte UTF-8 boundary safety (CJK + emoji)
    let multibyte = "こんにちは世界🚀".repeat(800);
    let out = enforce_budget(&multibyte, 1024, "utf8_test", false, &spill_cfg);
    assert!(out.truncated);
    assert!(out.final_bytes <= 1024);
    assert!(std::str::from_utf8(out.text.as_bytes()).is_ok());

    // 50 KB simulated failure log: root cause at line 15, final summary at line 1200
    let mut log = String::with_capacity(55_000);
    for i in 1..=1200 {
        if i == 15 {
            log.push_str("error[E0425]: ROOT_CAUSE_BURIAL cannot find value `alpha` in this scope\n");
        } else if i == 1200 {
            log.push_str("test result: FAILED. 12 passed; 1 failed; FINAL_SUMMARY_MARKER\n");
        } else {
            log.push_str(&format!("[build] compiling unit {:04} padding_payload_abcdef0123456789\n", i));
        }
    }

    let folded = enforce_budget(&log, DEFAULT_MAX_OUTPUT_BYTES, "failure_log", true, &spill_cfg);
    assert!(folded.truncated);
    assert!(folded.final_bytes <= DEFAULT_MAX_OUTPUT_BYTES);
    assert!(folded.text.contains("ROOT_CAUSE_BURIAL"));
    assert!(folded.text.contains("FINAL_SUMMARY_MARKER"));

    let spill_path = folded.spill_path.expect("spill file must be written");
    let spill_contents = std::fs::read_to_string(&spill_path).unwrap();
    assert_eq!(spill_contents, log, "spill file must match raw output byte-for-byte");
}

#[tokio::test]
async fn test_cache_coherency_and_warm_hits() {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("sample.rs");
    std::fs::write(&file, "pub fn alpha_v1() {}\n").unwrap();

    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let cache = WorkspaceCache::new(true, 16 * 1024 * 1024);
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    let mk = |pat: &str| SearchRequest {
        cwd: Some(tmp.path().to_string_lossy().into_owned()),
        queries: vec![SearchQuery {
            query_type: SearchQueryType::Text,
            pattern: pat.to_string(),
            path: None,
            glob: None,
            output_mode: Some(SearchOutputMode::Content),
            case_sensitive: Some(true),
            context_lines: None,
            enclosing_symbol: None,
            max_results: None,
        }],
        max_output_bytes: None,
    };

    let r1 = run_batch_search(mk("alpha_v1"), &fence, &cache, &spill).await.unwrap();
    assert!(r1.text.contains("alpha_v1"));
    assert_eq!(r1.cache_misses, 1);

    // Second search hits RAM cache
    let r2 = run_batch_search(mk("alpha_v1"), &fence, &cache, &spill).await.unwrap();
    assert!(r2.cache_hits >= 1);

    // Modify file on disk (different size) — must immediately reflect new content (0 stale reads)
    std::fs::write(&file, "pub fn alpha_v2_updated_symbol() {}\n").unwrap();
    let r3 = run_batch_search(mk("alpha_v2_updated_symbol"), &fence, &cache, &spill).await.unwrap();
    assert!(r3.text.contains("alpha_v2_updated_symbol"));
}

#[tokio::test]
async fn test_dag_ordering_fail_fast_and_ci_default() {
    let tmp = TempDir::new().unwrap();
    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    let res = run_batch_exec(
        BatchExecRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            commands: vec![
                ExecJob { id: Some("a".into()), command: "echo step_a".into(), cwd: None, after: vec![], timeout_sec: Some(10) },
                ExecJob { id: Some("b".into()), command: "echo step_b".into(), cwd: None, after: vec![], timeout_sec: Some(10) },
                ExecJob { id: Some("c".into()), command: "echo step_c".into(), cwd: None, after: vec!["a".into(), "b".into()], timeout_sec: Some(10) },
                ExecJob { id: Some("d".into()), command: "echo step_d".into(), cwd: None, after: vec!["c".into()], timeout_sec: Some(10) },
            ],
            concurrency: Some(2),
            timeout_sec: Some(10),
            output_mode: Some(BatchOutputMode::Full),
            fail_fast: Some(false),
            max_output_bytes: None,
        },
        &fence,
        &spill,
    )
    .await
    .unwrap();

    assert_eq!(res.passed, 4);
    assert_eq!(res.failed, 0);
    assert!(res.text.contains("step_d"));

    // Dependency failure skips downstream job
    let fail_res = run_batch_exec(
        BatchExecRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            commands: vec![
                ExecJob { id: Some("bad".into()), command: "exit 1".into(), cwd: None, after: vec![], timeout_sec: Some(10) },
                ExecJob { id: Some("after_bad".into()), command: "echo never".into(), cwd: None, after: vec!["bad".into()], timeout_sec: Some(10) },
            ],
            concurrency: Some(2),
            timeout_sec: Some(10),
            output_mode: Some(BatchOutputMode::Compact),
            fail_fast: Some(false),
            max_output_bytes: None,
        },
        &fence,
        &spill,
    )
    .await
    .unwrap();
    assert_eq!(fail_res.failed, 1);
    assert_eq!(fail_res.skipped, 1);
}

#[cfg(windows)]
#[tokio::test]
async fn test_windows_orphan_pipe_hang_immunity() {
    let tmp = TempDir::new().unwrap();
    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    // Root cmd prints READY and spawns a detached background ping (~10s) inheriting stdout/stderr
    let cmd = "echo READY && start /b ping -n 11 127.0.0.1 >nul";
    let t0 = Instant::now();
    let res = run_batch_exec(
        BatchExecRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            commands: vec![ExecJob {
                id: Some("orphan".into()),
                command: cmd.into(),
                cwd: None,
                after: vec![],
                timeout_sec: Some(15),
            }],
            concurrency: Some(1),
            timeout_sec: Some(15),
            output_mode: Some(BatchOutputMode::Full),
            fail_fast: Some(false),
            max_output_bytes: None,
        },
        &fence,
        &spill,
    )
    .await
    .unwrap();

    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        elapsed_ms < 3_000,
        "orphan pipe stalled for {}ms (expected <3000ms, not 10s)",
        elapsed_ms
    );
    assert!(res.text.contains("READY"), "output was: {}", res.text);
}

#[test]
fn test_outline_and_slices_multilang_accuracy() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("demo.rs"),
        "pub struct Engine {\n    pub id: u32,\n}\n\npub fn compute<'a>(x: &'a str) -> &'static str {\n    let _ = x;\n    \"STATIC_OK\"\n}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("demo.py"),
        "class Worker:\n    def run(self):\n        return 123\n\ndef top_fn():\n    return 'ok'\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("doc.md"),
        "# Title\nIntro\n## Section A\nBody A\n## Section B\nBody B\n",
    )
    .unwrap();

    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let cache = WorkspaceCache::new(true, 8 * 1024 * 1024);
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    let out = run_outline(
        OutlineRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            paths: vec!["demo.rs".into(), "demo.py".into(), "doc.md".into()],
            mode: Some(OutlineMode::Outline),
            max_output_bytes: None,
        },
        &fence,
        &cache,
        &spill,
    )
    .unwrap();
    assert!(out.text.contains("L1-L3 [struct] Engine"));
    assert!(out.text.contains("L5-L8 [fn] compute"));
    assert!(out.text.contains("L5-L6 [def] top_fn"));
    assert!(out.text.contains("L3-L4 [heading] Section A"));

    let slices = run_read_slices(
        ReadSlicesRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            symbols: vec!["demo.rs::compute".into(), "demo.py::top_fn".into()],
            line_ranges: vec!["doc.md:3-4".into()],
            max_output_bytes: None,
        },
        &fence,
        &cache,
        &spill,
    )
    .unwrap();
    assert!(slices.text.contains("7:     \"STATIC_OK\""));
    assert!(slices.text.contains("6:     return 'ok'"));
    assert!(slices.text.contains("3: ## Section A"));
}

#[test]
fn test_security_fence_and_readonly_git_allowlist() {
    let outer = TempDir::new().unwrap();
    let root = outer.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(outer.path().join("secret.txt"), "top-secret").unwrap();

    let fence = PathFence::new(Some(root.clone())).unwrap();
    assert!(fence.resolve_existing(&root, "../secret.txt").is_err());
    assert!(
        fence
            .resolve_existing(&root, &outer.path().join("secret.txt").to_string_lossy())
            .is_err()
    );

    // Read-only git allowlist
    assert!(validate_readonly_git_args("status --short").is_ok());
    assert!(validate_readonly_git_args("log -n 5 --oneline").is_ok());
    assert!(validate_readonly_git_args("push origin main").is_err());
    assert!(validate_readonly_git_args("commit -m nope").is_err());
    assert!(validate_readonly_git_args("diff --ext-diff").is_err());
    assert!(validate_readonly_git_args("log -c core.pager=calc").is_err());
    assert!(validate_readonly_git_args("branch -D main").is_err());
    assert!(validate_readonly_git_args("status; whoami").is_err());
}

#[test]
fn test_session_start_hook_and_transcript_comparator() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("Cargo.toml"), "[package]\nname=\"t\"\n").unwrap();

    // Valid workspace snapshot
    let t0 = Instant::now();
    let out = run_session_start_hook(&json!({"cwd": tmp.path()}).to_string());
    assert!(t0.elapsed().as_millis() < 250);
    let parsed: Value = serde_json::from_str(&out).unwrap();
    let msg = parsed
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .unwrap();
    assert!(msg.contains("Cargo.toml"));
    assert!(msg.len() <= 1_500);

    // Fail-open on malformed stdin or missing directory
    assert_eq!(run_session_start_hook("not-json"), "{}");
    assert_eq!(
        run_session_start_hook(&json!({"cwd": tmp.path().join("does-not-exist")}).to_string()),
        "{}"
    );

    // Offline transcript A/B comparator
    let before = tmp.path().join("before.jsonl");
    let after = tmp.path().join("after.jsonl");
    std::fs::write(
        &before,
        concat!(
            "{\"role\":\"assistant\",\"timestampMs\":1000,\"toolCalls\":[{\"name\":\"run_command\",\"arguments\":{\"CommandLine\":\"rg a\"}}]}\n",
            "{\"role\":\"tool\",\"timestampMs\":2000,\"content\":\"truncated due to being too long output.txt\"}\n",
            "{\"role\":\"assistant\",\"timestampMs\":70000,\"toolCalls\":[{\"name\":\"run_command\",\"arguments\":{\"CommandLine\":\"rg b\"}}]}\n",
            "{\"role\":\"tool\",\"timestampMs\":71000,\"content\":\"match b\"}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        &after,
        concat!(
            "{\"role\":\"assistant\",\"timestampMs\":1000,\"toolCalls\":[{\"name\":\"core_search\",\"arguments\":{\"queries\":[{\"type\":\"text\",\"pattern\":\"a\"},{\"type\":\"text\",\"pattern\":\"b\"}]}}]}\n",
            "{\"role\":\"tool\",\"timestampMs\":1500,\"content\":\"a\\nb\"}\n"
        ),
    )
    .unwrap();

    let s_before = analyze_transcript(&before).unwrap();
    assert_eq!(s_before.turns, 2);
    assert_eq!(s_before.logical_actions, 2);
    assert_eq!(s_before.disk_spills, 1);
    assert_eq!(s_before.gaps_over_60s, 1);

    let cmp = compare_transcripts(&before, &after).unwrap();
    assert!(cmp.delta_turns_per_10_actions_pct < 0.0);
    assert_eq!(cmp.delta_spills, -1);
    assert_eq!(cmp.delta_gaps_over_60s, -1);
}

#[tokio::test]
async fn test_enclosing_symbol_and_related_search() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    let tests_dir = tmp.path().join("tests");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests_dir).unwrap();

    std::fs::write(
        src.join("billing.rs"),
        "pub fn calculate_invoice(cents: u64) -> u64 {\n    let fee = cents / 10;\n    cents + fee // TARGET_FEE_LINE\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("checkout.rs"),
        "use crate::billing::calculate_invoice;\npub fn run() { let _ = calculate_invoice(100); }\n",
    )
    .unwrap();
    std::fs::write(
        tests_dir.join("billing_test.rs"),
        "#[test]\nfn checks_billing() {}\n",
    )
    .unwrap();

    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let cache = WorkspaceCache::new(true, 8 * 1024 * 1024);
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    let res = run_batch_search(
        SearchRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            queries: vec![
                SearchQuery {
                    query_type: SearchQueryType::Text,
                    pattern: "TARGET_FEE_LINE".into(),
                    path: None,
                    glob: None,
                    output_mode: Some(SearchOutputMode::Content),
                    case_sensitive: Some(true),
                    context_lines: None,
                    enclosing_symbol: Some(true),
                    max_results: None,
                },
                SearchQuery {
                    query_type: SearchQueryType::Related,
                    pattern: "src/billing.rs".into(),
                    path: None,
                    glob: None,
                    output_mode: None,
                    case_sensitive: None,
                    context_lines: None,
                    enclosing_symbol: None,
                    max_results: None,
                },
            ],
            max_output_bytes: None,
        },
        &fence,
        &cache,
        &spill,
    )
    .await
    .unwrap();

    assert!(
        res.text.contains("[in fn calculate_invoice]"),
        "expected enclosing symbol annotation, got:\n{}",
        res.text
    );
    assert!(res.text.contains("tests/billing_test.rs"));
    assert!(res.text.contains("src/checkout.rs"));
}

#[test]
fn test_outline_vue_css_and_sql() {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("App.vue"),
        "<template>\n  <div class=\"card\">Hi</div>\n</template>\n<script setup>\nexport function onSave() {\n  return true;\n}\n</script>\n<style scoped>\n.card { color: red; }\n</style>\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("theme.css"),
        ".card {\n  padding: 12px;\n}\n@media (max-width: 600px) {\n  .card { padding: 6px; }\n}\n",
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("schema.sql"),
        "CREATE TABLE users (\n  id INT PRIMARY KEY\n);\nCREATE VIEW active_users AS SELECT * FROM users;\n",
    )
    .unwrap();

    let fence = PathFence::new(Some(tmp.path().to_path_buf())).unwrap();
    let cache = WorkspaceCache::new(true, 8 * 1024 * 1024);
    let spill = SpillConfig { enabled: false, dir: tmp.path().to_path_buf() };

    let out = run_outline(
        OutlineRequest {
            cwd: Some(tmp.path().to_string_lossy().into_owned()),
            paths: vec!["App.vue".into(), "theme.css".into(), "schema.sql".into()],
            mode: Some(OutlineMode::Outline),
            max_output_bytes: None,
        },
        &fence,
        &cache,
        &spill,
    )
    .unwrap();

    assert!(out.text.contains("L1-L3 [block] <template>"));
    assert!(out.text.contains("L5-L7 [function] onSave"));
    assert!(out.text.contains("L1-L3 [rule] .card"));
    assert!(out.text.contains("L4-L6 [at-rule] @media (max-width: 600px)"));
    assert!(out.text.contains("L1-L3 [table] users"));
    assert!(out.text.contains("L4-L4 [view] active_users"));
}

#[test]
fn test_install_and_uninstall_project_scoped() {
    use antigravity_core::install::{install_plugin, uninstall_plugin, InstallOptions};

    let tmp = TempDir::new().unwrap();
    // Dry-run does not create files
    let dry = install_plugin(&InstallOptions {
        project_dir: Some(tmp.path().to_path_buf()),
        dry_run: true,
        lazy: false,
        tools: None,
    })
    .unwrap();
    assert!(!dry.target_dir.exists());

    // Real project-scoped install
    let rep = install_plugin(&InstallOptions {
        project_dir: Some(tmp.path().to_path_buf()),
        dry_run: false,
        lazy: true,
        tools: Some(vec!["core_search".into(), "core_outline".into()]),
    })
    .unwrap();
    assert!(rep.target_dir.join("plugin.json").is_file());
    assert!(rep.target_dir.join("mcp_config.json").is_file());
    assert!(rep.target_dir.join("hooks.json").is_file());
    assert!(rep.target_dir.join("rules").join("AGENTS.md").is_file());
    let mcp_cfg = std::fs::read_to_string(rep.target_dir.join("mcp_config.json")).unwrap();
    assert!(mcp_cfg.contains("\"eager\": false"));
    assert!(mcp_cfg.contains("core_search,core_outline"));

    // Uninstall removes cleanly
    let (removed_dir, existed) = uninstall_plugin(Some(tmp.path()), false).unwrap();
    assert!(existed);
    assert!(!removed_dir.exists());
}

#[test]
fn test_local_dashboard_http_responses() {
    use antigravity_core::metrics::MetricEvent;
    use antigravity_core::ui::build_http_response;

    let tmp = TempDir::new().unwrap();
    let ledger = MetricsLedger::with_path(tmp.path().join("metrics.jsonl"), true);
    ledger.record(&MetricEvent {
        ts: "2026-12-09T15:00:00Z".into(),
        tool: "core_search".into(),
        logical_ops: 4,
        duration_ms: 12,
        raw_bytes: 5000,
        returned_bytes: 1200,
        spilled: false,
        cache_hits: 30,
        cache_misses: 5,
        ok: true,
    });

    let (status_html, ct_html, html) = build_http_response("GET / HTTP/1.1", &ledger);
    assert_eq!(status_html, 200);
    assert!(ct_html.contains("text/html"));
    assert!(html.contains("ANTIGRAVITY CORE"));

    let (status_api, ct_api, body) = build_http_response("GET /api/metrics HTTP/1.1", &ledger);
    assert_eq!(status_api, 200);
    assert!(ct_api.contains("application/json"));
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["total_calls"].as_u64(), Some(1));
    assert_eq!(parsed["total_logical_ops"].as_u64(), Some(4));
    assert_eq!(parsed["bytes_saved_inline"].as_u64(), Some(3800));

    let (status_405, _, _) = build_http_response("POST /api/metrics HTTP/1.1", &ledger);
    assert_eq!(status_405, 405);
}

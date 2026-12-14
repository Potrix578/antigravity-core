use crate::mcp::ALL_TOOL_NAMES;
use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub project_dir: Option<PathBuf>,
    pub dry_run: bool,
    pub lazy: bool,
    pub tools: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub target_dir: PathBuf,
    pub binary_path: PathBuf,
    pub dry_run: bool,
    pub backed_up_mcp_config: bool,
}

pub fn resolve_plugin_dir(project_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(proj) = project_dir {
        return Ok(proj.join(".agents").join("plugins").join("antigravity-core"));
    }
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .context("could not determine user home directory")?;
    Ok(PathBuf::from(home)
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("antigravity-core"))
}

pub fn install_plugin(opts: &InstallOptions) -> Result<InstallReport> {
    let target_dir = resolve_plugin_dir(opts.project_dir.as_deref())?;
    let exe_name = if cfg!(windows) { "agcore.exe" } else { "agcore" };
    let bin_dir = target_dir.join("bin");
    let binary_path = bin_dir.join(exe_name);
    let rules_dir = target_dir.join("rules");

    if let Some(ref tools) = opts.tools {
        for t in tools {
            if !ALL_TOOL_NAMES.contains(&t.as_str()) {
                bail!("unknown tool '{}' (valid: {})", t, ALL_TOOL_NAMES.join(", "));
            }
        }
    }

    let current_exe = std::env::current_exe().context("failed to locate current agcore binary")?;
    let mcp_path = target_dir.join("mcp_config.json");
    let backed_up = mcp_path.exists();

    if opts.dry_run {
        return Ok(InstallReport {
            target_dir,
            binary_path,
            dry_run: true,
            backed_up_mcp_config: backed_up,
        });
    }

    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&rules_dir)?;

    // Backup existing mcp_config.json before replacing
    if backed_up {
        let bak = target_dir.join("mcp_config.json.bak");
        let _ = std::fs::copy(&mcp_path, &bak);
    }

    // Safe binary swap (handles Windows file lock if MCP server is currently running)
    if current_exe != binary_path {
        #[cfg(windows)]
        {
            // Clean up any previously rotated binaries that are no longer locked
            if let Ok(rd) = std::fs::read_dir(&bin_dir) {
                for entry in rd.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if name.starts_with("agcore.exe.old") {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
            }
            if binary_path.exists() {
                let ts = chrono::Utc::now().timestamp_millis();
                let old = bin_dir.join(format!("agcore.exe.old.{}", ts));
                let _ = std::fs::rename(&binary_path, &old);
            }
        }
        std::fs::copy(&current_exe, &binary_path).with_context(|| {
            format!(
                "failed to copy {} -> {}",
                current_exe.display(),
                binary_path.display()
            )
        })?;
    }

    // plugin.json
    let plugin_json = json!({
        "name": "antigravity-core",
        "displayName": "ANTIGRAVITY CORE",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Original Rust MCP optimization engine for Google Antigravity: concurrent/DAG batch execution, cached multi-query search, structural outlines, selective reading, and compact context-safe output without replacing native edits.",
        "license": "MIT",
        "keywords": ["antigravity", "mcp", "rust", "performance", "batch", "search", "outline"]
    });
    std::fs::write(
        target_dir.join("plugin.json"),
        serde_json::to_string_pretty(&plugin_json)?,
    )?;

    // mcp_config.json
    let mut args = vec!["mcp".to_string()];
    if let Some(ref tools) = opts.tools {
        if !tools.is_empty() {
            args.push("--tools".to_string());
            args.push(tools.join(","));
        }
    }
    let active_tools: Vec<&str> = match &opts.tools {
        Some(list) if !list.is_empty() => list.iter().map(|s| s.as_str()).collect(),
        _ => ALL_TOOL_NAMES.to_vec(),
    };
    let mut tools_map = Map::new();
    for t in active_tools {
        tools_map.insert(t.to_string(), json!({ "eager": !opts.lazy }));
    }
    let command_str = binary_path.to_string_lossy().replace('\\', "/");
    let mcp_json = json!({
        "mcpServers": {
            "core": {
                "command": command_str,
                "args": args,
                "tools": Value::Object(tools_map)
            }
        }
    });
    std::fs::write(&mcp_path, serde_json::to_string_pretty(&mcp_json)?)?;

    // hooks.json (OS-appropriate command syntax)
    let hook_cmd = if cfg!(windows) {
        "bin\\agcore.exe snapshot"
    } else {
        "./bin/agcore snapshot"
    };
    let hooks_json = json!({
        "antigravity-core-snapshot": {
            "SessionStart": [{
                "type": "command",
                "command": hook_cmd,
                "timeout": 5
            }]
        }
    });
    std::fs::write(
        target_dir.join("hooks.json"),
        serde_json::to_string_pretty(&hooks_json)?,
    )?;

    // rules/AGENTS.md (preserves any user rules/AGENTS.local.md untouched)
    std::fs::write(rules_dir.join("AGENTS.md"), DEFAULT_AGENTS_RULES)?;

    Ok(InstallReport {
        target_dir,
        binary_path,
        dry_run: false,
        backed_up_mcp_config: backed_up,
    })
}

pub fn uninstall_plugin(project_dir: Option<&Path>, dry_run: bool) -> Result<(PathBuf, bool)> {
    let target_dir = resolve_plugin_dir(project_dir)?;
    let existed = target_dir.exists();
    if existed && !dry_run {
        std::fs::remove_dir_all(&target_dir).with_context(|| {
            format!(
                "failed to remove {} (close active Antigravity session if agcore.exe is locked)",
                target_dir.display()
            )
        })?;
    }
    Ok((target_dir, existed))
}

const DEFAULT_AGENTS_RULES: &str = r#"---
trigger: always_on
---
# ANTIGRAVITY CORE — Hybrid Tool Routing Rules

ANTIGRAVITY CORE complements Antigravity's native tools without replacing native file editing, inline diff review, checkpoints, or locally allowlisted reads.

## Routing Matrix

| Task | Preferred Tool | Why |
| :--- | :--- | :--- |
| Read 1–2 files (`<=800` lines) or large contiguous ranges | Native `read_file` (parallel) | Locally allowlisted (`~7 ms`, 0 cloud review) |
| Edit or create any file | Native `edit_file` / `write_file` | Preserves native inline diff cards, per-hunk review & checkpoints |
| `>=2` text, regex, symbol, related, glob, fuzzy path, or read-only git queries | `core_search` | 1 concurrent in-process cached call (`<=8.8 KB`; `enclosing_symbol: true` over high context) |
| Map unknown large files (`>800` lines) or `>=3` unknown files | `core_outline` | Structural `[start, end]` map or `skeleton` before targeted reads |
| Pull specific symbol bodies or scattered line windows across files | `core_read_slices` | Exact `path::Symbol` and `path:start-end` slices in 1 call |
| Run `>=2` non-interactive build/test/lint/diagnostic commands (or noisy logs) | `core_batch_exec` | Concurrent/DAG execution, Win32 orphan-pipe guard, Head-Tail failure folding |

## Guidelines

1. **Direct eager calls & `toolSummary`**: When calling `core_*` under eager loading, include a short `toolSummary` and explicit `cwd`. Avoid `batch=1` MCP wrappers for single small reads or single short commands.
2. **Quota & context hygiene (without dropping useful context)**:
   - Start broad `core_search` with `output_mode: "files_with_matches"` or `"count"` and use `enclosing_symbol: true` instead of large `context_lines`.
   - Batch same-file edits into a single `edit_file(Edits=[...])` call; never re-read lines already in context unless the file changed.
   - Past ~150k tokens (or after finishing a screenshot/UI phase), suggest `/compact` or a fresh session; in >150k sessions, delegate bulk image/screenshot checks to a subagent returning text-only findings.
3. **Preserve full diagnostic context**: When output is folded with `[Full output saved: <path>]`, inspect specific line ranges of the spill file with native `read_file` or `core_search`—never guess missing lines.
4. **Subagent / Swarm fallback**: If MCP tools are not mounted in a subagent or swarm worker, run `agcore cli <search|outline|slice|exec>` directly.

## Quick Schemas (`ServerName: "antigravity-core_core"`)

- `core_batch_exec`: `{ cwd?, commands: [{ id?, command, cwd?, after?, timeout_sec? }], concurrency?: 1..8, timeout_sec?: 1..150, output_mode?: "compact"|"full", fail_fast?: bool, max_output_bytes?: 500..64000 }`
- `core_search`: `{ cwd?, queries: [{ type: "text"|"regex"|"symbol"|"related"|"glob"|"fuzzy_path"|"git_readonly", pattern, path?, glob?, output_mode?: "content"|"files_with_matches"|"count", case_sensitive?, context_lines?: 0..10, enclosing_symbol?: bool, max_results?: 1..200 }], max_output_bytes?: 500..64000 }`
- `core_outline`: `{ cwd?, paths: string[], mode?: "outline"|"skeleton", max_output_bytes?: 1000..64000 }`
- `core_read_slices`: `{ cwd?, symbols?: ["path::Sym1,Type.m"], line_ranges?: ["path:10-40,80-100"], max_output_bytes?: 1000..64000 }`
"#;

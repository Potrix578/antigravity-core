# Security Policy

## Design Principles & Boundaries

1. **Non-Mutating Phase 1 MCP Surface:** ANTIGRAVITY CORE exposes strictly 4 tools (`core_batch_exec`, `core_search`, `core_outline`, `core_read_slices`) and **zero file-mutating MCP tools**. All source edits stay on Google Antigravity's native `edit_file` / `write_file` workflow.
2. **Policy Compliance:** ANTIGRAVITY CORE uses only documented Antigravity plugin/MCP/hook interfaces (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`). It never modifies model selection, reasoning settings, authentication, quota mechanisms, or safety monitors.
3. **Workspace Root Fence (`--root` / `AGCORE_ROOT`):**
   - Canonicalizes paths on all file, outline, slice, search, and `cwd` operations, blocking `..` traversal, out-of-root absolute paths, and symlink/junction escapes.
   - **Important:** `--root` is a filesystem/cwd guardrail, **not** an OS process or network sandbox. Commands executed by `core_batch_exec` run under the local user account. Use a VM, container, or Windows Sandbox for untrusted repositories.
4. **Read-Only Git Allowlist (`git_readonly`):**
   - Permits only read-only `git` subcommands (`status`, `diff`, `log`, `show`, `branch`, `rev-parse`, `ls-files`, `ls-tree`, `blame`, `shortlog`, `describe`, `tag`, `remote`, `grep`, `rev-list`, `cat-file`).
   - Blocks shell metacharacters, mutating subcommands/flags, and dangerous config/hook injection flags (`-c`, `--config-env`, `--ext-diff`, `--textconv`, `--upload-pack`, `--output`, etc.).
5. **100% Local Privacy & Loopback-Only Dashboard:**
   - Zero outbound network requests and zero telemetry uploads.
   - Local `metrics.jsonl` records only aggregate operational counts, durations, byte sizes, and cache hits — never file contents, search patterns, command arguments, or user paths.
   - `agcore ui` binds strictly to `127.0.0.1` with `X-Frame-Options: DENY`, `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`, and strict CSP headers.

## Reporting a Vulnerability

Please open a private security advisory on GitHub (or avoid posting exploit details publicly) with reproduction steps, OS/toolchain version, and affected command/tool.

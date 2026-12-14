---
trigger: always_on
---
# ANTIGRAVITY CORE — Hybrid Tool Routing Rules

ANTIGRAVITY CORE complements Antigravity's native tools without replacing native file editing, inline diff review, checkpoints, or locally allowlisted reads.

## Routing Matrix

| Task | Preferred Tool | Why |
| :--- | :--- | :--- |
| Read 1–2 files (`<=800` lines) or large contiguous ranges | Native `read_file` (parallel) | Locally allowlisted (`~7 ms`, 0 cloud review) |
| Edit or create any file | Native `edit_file` / `write_file` | Preserves native inline diff cards, per-hunk review & checkpoints |
| `>=2` text, regex, symbol, glob, fuzzy path, or read-only git queries | `core_search` | 1 concurrent in-process cached call (`<=8.8 KB`) |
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
- `core_search`: `{ cwd?, queries: [{ type: "text"|"regex"|"symbol"|"glob"|"fuzzy_path"|"git_readonly", pattern, path?, glob?, output_mode?: "content"|"files_with_matches"|"count", case_sensitive?, context_lines?: 0..10, max_results?: 1..200 }], max_output_bytes?: 500..64000 }`
- `core_outline`: `{ cwd?, paths: string[], mode?: "outline"|"skeleton", max_output_bytes?: 1000..64000 }`
- `core_read_slices`: `{ cwd?, symbols?: ["path::Sym1,Type.m"], line_ranges?: ["path:10-40,80-100"], max_output_bytes?: 1000..64000 }`

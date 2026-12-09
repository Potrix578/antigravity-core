# ANTIGRAVITY CORE (`agcore`)

**Original Rust-based MCP optimization engine for Google Antigravity.**

`agcore` is a single standalone Rust binary (zero external runtime dependencies) that reduces LLM round-trip turns, Windows shell overhead, and context bloat during multi-file coding sessions — while preserving **100%** of Google Antigravity's native `edit_file` inline diffs, per-hunk review UI, tool-step checkpoints, and locally allowlisted `read_file` fast path.

---

## Key Features

- **Strictly 4 Non-Mutating MCP Tools (`agcore mcp`):**
  - `core_batch_exec` — Run 1–12 non-interactive build, test, lint, or diagnostic commands concurrently or as a dependency DAG (`id`, `after`), with `CI=1` defaults, Windows Job Object + **150 ms orphan-pipe close** (eliminating 25–60 s hangs), ANSI stripping, and **Head-Tail failure folding**.
  - `core_search` — Run 1–20 concurrent workspace queries (`text`, `regex`, `symbol`, `related`, `glob`, `fuzzy_path`, `git_readonly`) in-process over a 16-way sharded **64 MB RAM cache** with live Windows `ReadDirectoryChangesW` invalidation and optional `enclosing_symbol` annotations.
  - `core_outline` — Extract structural `[start_line, end_line]` maps (`outline`) or signature skeletons (`skeleton`) across up to 40 files (Rust, TS/JS, Python, Go, C/C++/Java/C#, Vue/Svelte/HTML, CSS/SCSS/Less, SQL, Markdown, JSON/YAML/TOML).
  - `core_read_slices` — Read targeted symbol bodies (`path::Symbol`) and/or line windows (`path:start-end`) across multiple files in one call.
- **Antigravity-First Compatibility:**
  - Deterministic static `tools/list` order (KV prompt-cache prefix alignment), **`2.7 KB`** total schema, **0 `anyOf`/`oneOf`/`$ref`**, graceful eager-mode `toolSummary` handling, and `--schema-compat=minimal`.
  - Strict UTF-8 char-boundary-safe **`<= 8,800 B`** inline cap (avoids Antigravity's `10 KB` disk-spill extra turn) with atomic spill files (`[Full output saved: <path>]`) so zero diagnostic context is ever silently dropped.
  - Zero `PreToolUse` blocking hooks; optional fail-open `SessionStart` snapshot (`<50 ms`, `<=1.5 KB`).
  - Zero changes to model selection, reasoning settings, authentication, safety monitors, or quota mechanisms.
- **Local Metrics, Dashboard & Benchmarks:**
  - Privacy-safe local `metrics.jsonl` (`agcore metrics`) and loopback-only (`127.0.0.1`) web dashboard (`agcore ui`).
  - Reproducible before/after microbenchmark harness (`agcore bench`) and 100% offline Antigravity `transcript.jsonl` A/B comparator (`agcore analyze`).

---

## Quick Start

### Build from Source (Rust >= 1.85)

```powershell
cargo test
cargo build --release
.\target\release\agcore.exe doctor
```

### Install as a Google Antigravity Plugin

```powershell
# Preview target paths without writing
.\target\release\agcore.exe install --dry-run

# Install globally (~/.gemini/config/plugins/antigravity-core)
.\target\release\agcore.exe install

# Or install scoped to a single repository (<repo>/.agents/plugins/antigravity-core)
.\target\release\agcore.exe install --project C:\path\to\your-repo
```

Start a **new Antigravity session** to load the MCP server, rules, and `SessionStart` hook.

To uninstall cleanly at any time:

```powershell
.\target\release\agcore.exe uninstall
```

---

## Commands Reference

| Command | Purpose |
| :--- | :--- |
| `agcore mcp [--root <dir>] [--tools <list>] [--schema-compat minimal\|standard]` | Run the stdio JSON-RPC 2.0 MCP server |
| `agcore install [--dry-run] [--project <dir>] [--tools <list>] [--lazy]` | Install or update the Antigravity plugin (with `.bak` backup) |
| `agcore uninstall [--dry-run] [--project <dir>]` | Cleanly remove the installed plugin |
| `agcore ui [--port 47832] [--no-open]` | Launch the 100% local loopback (`127.0.0.1`) metrics dashboard |
| `agcore metrics [--since <rfc3339>] [--json]` | Print local privacy-safe telemetry summary |
| `agcore bench [--workspace <dir>] [--json]` | Run reproducible before/after microbenchmarks |
| `agcore analyze --file <t.jsonl>` / `--before <a.jsonl> --after <b.jsonl>` | Offline Antigravity transcript analyzer & A/B comparator |
| `agcore doctor` | Verify MCP handshake, schema invariants (`0 anyOf/oneOf/$ref`), and snapshot hook |
| `agcore cli <search\|outline\|slice\|exec>` | Direct CLI parity mode for subagents/swarm workers without mounted MCP |

---

## Benchmarks (Windows 11 Release Build)

Measured via `agcore bench` comparing stock serial PowerShell / full-file reads against ANTIGRAVITY CORE:

| Track | Baseline | ANTIGRAVITY CORE | Result |
| :--- | ---: | ---: | :--- |
| **6-Query Search** | `1,675 ms` (6 serial PS calls) | `40 ms` cold / **`18 ms`** warm | **`93.1×` faster** (`912` cache hits, `625 B` inline) |
| **Selective Reading** (`>1,000`-line file) | `26,368 B` full read | **`6,494 B`** outline + slice | **`75.4%` byte reduction**, **`100%` target recall** |
| **4-Job Batch Exec** | `931 ms` (4 serial PS calls) | **`45 ms`** (1 batched call) | **`20.7×` faster** (`298 B` inline, `0` spills) |
| **50 KB Failure Fold** | `87,591 B` raw log | **`8,657 B`** inline | Root cause + summary retained, **exact spill match** |
| **SessionStart Snapshot** | — | **`0 ms`** (`164 B`) | Well under `50 ms` / `1,500 B` limits |

---

## Trade-offs & Scope

- **Best for:** Multi-file coding, codebase exploration, refactoring, and build/test loops.
- **Minimal impact on:** Short 1–2 turn Q&A chats or single-file small reads (intentionally routed to native `read_file` / `edit_file`).
- **Security & Privacy:** See [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE)

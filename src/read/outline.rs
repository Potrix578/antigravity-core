use crate::cache::WorkspaceCache;
use crate::fs::fence::display_rel_path;
use crate::fs::PathFence;
use crate::output::{enforce_budget, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES};
use anyhow::{bail, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

const MAX_OUTLINE_FILES: usize = 40;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutlineMode {
    #[default]
    Outline,
    Skeleton,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OutlineRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    pub paths: Vec<String>,
    #[serde(default)]
    pub mode: Option<OutlineMode>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub kind: &'static str,
    pub name: String,
    pub signature: String,
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Debug, Clone)]
pub struct OutlineResult {
    pub text: String,
    pub raw_bytes: usize,
    pub final_bytes: usize,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
    pub file_count: usize,
}

pub fn run_outline(
    req: OutlineRequest,
    fence: &PathFence,
    cache: &Arc<WorkspaceCache>,
    spill_cfg: &SpillConfig,
) -> Result<OutlineResult> {
    if req.paths.is_empty() {
        bail!("paths must contain at least 1 file");
    }
    if req.paths.len() > MAX_OUTLINE_FILES {
        bail!("paths supports at most {} files per call", MAX_OUTLINE_FILES);
    }

    let cwd = fence.resolve_cwd(req.cwd.as_deref())?;
    let mode = req.mode.unwrap_or_default();
    let mut blocks = Vec::with_capacity(req.paths.len());

    for raw_path in &req.paths {
        let resolved = match fence.resolve_existing(&cwd, raw_path) {
            Ok(p) => p,
            Err(e) => {
                blocks.push(format!("=== {} ===\nERROR: {}", raw_path, e));
                continue;
            }
        };
        let rel = display_rel_path(&cwd, &resolved);
        let cached = match cache.read_text(&resolved) {
            Ok(c) => c,
            Err(e) => {
                blocks.push(format!("=== {} ===\nERROR: {}", rel, e));
                continue;
            }
        };
        let total_lines = cached.content.lines().count();
        let symbols = extract_symbols(&resolved, &cached.content);
        let mut section = format!("=== {} ({} lines) ===", rel, total_lines);
        if symbols.is_empty() {
            section.push_str("\n(no structural symbols detected; use native read_file for full content)");
        } else {
            for sym in symbols {
                match mode {
                    OutlineMode::Outline => {
                        section.push_str(&format!(
                            "\nL{}-L{} [{}] {}",
                            sym.start_line, sym.end_line, sym.kind, sym.name
                        ));
                    }
                    OutlineMode::Skeleton => {
                        section.push_str(&format!(
                            "\nL{}-L{} {}",
                            sym.start_line, sym.end_line, sym.signature
                        ));
                    }
                }
            }
        }
        blocks.push(section);
    }

    let combined = format!(
        "{}\n\n[heuristic lexical index — pair with core_read_slices or native read_file for exact body context]",
        blocks.join("\n\n")
    );
    let cap = req
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .clamp(1_000, 64_000);
    let outcome = enforce_budget(&combined, cap, "outline", false, spill_cfg);

    Ok(OutlineResult {
        text: outcome.text,
        raw_bytes: outcome.raw_bytes,
        final_bytes: outcome.final_bytes,
        truncated: outcome.truncated,
        spill_path: outcome.spill_path,
        file_count: req.paths.len(),
    })
}

/// Extract structural symbols with 1-based `[start_line, end_line]` ranges across
/// common programming, markup, and config languages.
pub fn extract_symbols(path: &Path, content: &str) -> Vec<SymbolEntry> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }

    match ext.as_str() {
        "rs" => extract_brace_lang(&lines, rust_patterns(), true),
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            extract_brace_lang(&lines, ts_js_patterns(), false)
        }
        "go" => extract_brace_lang(&lines, go_patterns(), false),
        "java" | "kt" | "cs" | "c" | "cc" | "cpp" | "h" | "hpp" | "swift" => {
            extract_brace_lang(&lines, clike_patterns(), false)
        }
        "py" => extract_python(&lines),
        "vue" | "svelte" | "html" | "htm" => extract_markup_sfc(&lines),
        "css" | "scss" | "less" => extract_css(&lines),
        "sql" => extract_sql(&lines),
        "md" | "markdown" => extract_markdown(&lines),
        "json" => extract_json_top(&lines),
        "yaml" | "yml" => extract_yaml_top(&lines),
        "toml" => extract_toml(&lines),
        _ => extract_brace_lang(&lines, generic_patterns(), false),
    }
}

struct LangPattern {
    kind: &'static str,
    regex: &'static Regex,
}

fn rust_patterns() -> &'static [LangPattern] {
    static PATS: OnceLock<Vec<LangPattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            LangPattern {
                kind: "fn",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "struct",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "enum",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?enum\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "trait",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:unsafe\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "impl",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:unsafe\s+)?impl(?:<[^>]*>)?\s+([A-Za-z0-9_:<> ]+?)(?:\s+where\b|\s*\{)").unwrap(),
                )),
            },
            LangPattern {
                kind: "mod",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
        ]
    })
}

fn ts_js_patterns() -> &'static [LangPattern] {
    static PATS: OnceLock<Vec<LangPattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            LangPattern {
                kind: "class",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][A-Za-z0-9_$]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "interface",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?interface\s+([A-Za-z_$][A-Za-z0-9_$]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "type",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?type\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=").unwrap(),
                )),
            },
            LangPattern {
                kind: "function",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s+([A-Za-z_$][A-Za-z0-9_$]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "const",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?const\s+([A-Za-z_$][A-Za-z0-9_$]*)\s*=\s*(?:async\s*)?(?:\([^)]*\)|[A-Za-z_$][A-Za-z0-9_$]*)\s*=>").unwrap(),
                )),
            },
        ]
    })
}

fn go_patterns() -> &'static [LangPattern] {
    static PATS: OnceLock<Vec<LangPattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            LangPattern {
                kind: "func",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*func\s+(?:\([^)]*\)\s*)?([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "type",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*type\s+([A-Za-z_][A-Za-z0-9_]*)\s+(?:struct|interface)\b").unwrap(),
                )),
            },
        ]
    })
}

fn clike_patterns() -> &'static [LangPattern] {
    static PATS: OnceLock<Vec<LangPattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            LangPattern {
                kind: "class",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:public|private|protected|internal|abstract|final|static|\s)*(?:class|struct|interface|enum)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "method",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:public|private|protected|internal|static|async|virtual|override|final|\s)+[A-Za-z0-9_<>\[\], ?*&]+\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap(),
                )),
            },
        ]
    })
}

fn generic_patterns() -> &'static [LangPattern] {
    static PATS: OnceLock<Vec<LangPattern>> = OnceLock::new();
    PATS.get_or_init(|| {
        vec![
            LangPattern {
                kind: "function",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?(?:async\s+)?(?:function|fn|func|def)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
            LangPattern {
                kind: "class",
                regex: Box::leak(Box::new(
                    Regex::new(r"^\s*(?:export\s+)?(?:class|struct|interface|enum)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
                )),
            },
        ]
    })
}

fn extract_brace_lang(lines: &[&str], pats: &[LangPattern], is_rust: bool) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
            continue;
        }
        for p in pats {
            if let Some(caps) = p.regex.captures(line) {
                if let Some(m) = caps.get(1) {
                    let name = m.as_str().trim().to_string();
                    let end_line = find_brace_block_end(lines, idx, is_rust);
                    let sig = trimmed.trim_end_matches('{').trim().to_string();
                    out.push(SymbolEntry {
                        kind: p.kind,
                        name,
                        signature: sig,
                        start_line: idx + 1,
                        end_line,
                    });
                    break;
                }
            }
        }
    }
    out
}

fn find_brace_block_end(lines: &[&str], start_idx: usize, is_rust: bool) -> usize {
    let mut depth: i32 = 0;
    let mut seen_open = false;
    for (offset, line) in lines[start_idx..].iter().enumerate() {
        let mut in_double_quote = false;
        let mut in_single_quote = false;
        let mut prev_escape = false;
        let bytes = line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if in_double_quote {
                if prev_escape {
                    prev_escape = false;
                } else if b == b'\\' {
                    prev_escape = true;
                } else if b == b'"' {
                    in_double_quote = false;
                }
                i += 1;
                continue;
            }
            if in_single_quote {
                if prev_escape {
                    prev_escape = false;
                } else if b == b'\\' {
                    prev_escape = true;
                } else if b == b'\'' {
                    in_single_quote = false;
                }
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                break;
            }
            if b == b'"' {
                in_double_quote = true;
            } else if b == b'\'' {
                if is_rust {
                    // In Rust, only char literals (`'x'`, `'\n'`, `'\u{...}'`) open a
                    // single-quoted token; lifetimes like `'a` and `'static` do not.
                    let is_char_lit = bytes.get(i + 1) == Some(&b'\\')
                        || bytes.get(i + 2) == Some(&b'\'');
                    if is_char_lit {
                        in_single_quote = true;
                    }
                } else {
                    in_single_quote = true;
                }
            } else if b == b'{' {
                depth += 1;
                seen_open = true;
            } else if b == b'}' {
                depth -= 1;
                if seen_open && depth <= 0 {
                    return start_idx + offset + 1;
                }
            } else if !seen_open && b == b';' {
                return start_idx + offset + 1;
            }
            i += 1;
        }
        if !seen_open && offset >= 6 {
            return start_idx + 1;
        }
    }
    lines.len()
}

fn extract_python(lines: &[&str]) -> Vec<SymbolEntry> {
    static PY_RE: OnceLock<Regex> = OnceLock::new();
    let re = PY_RE.get_or_init(|| {
        Regex::new(r"^(\s*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap()
    });
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            let indent = caps.get(1).map(|m| m.as_str().len()).unwrap_or(0);
            let kind = if caps.get(2).map(|m| m.as_str()) == Some("class") {
                "class"
            } else {
                "def"
            };
            let name = caps.get(3).unwrap().as_str().to_string();
            let mut end = idx + 1;
            for (j, next_line) in lines.iter().enumerate().skip(idx + 1) {
                let t = next_line.trim();
                if t.is_empty() || t.starts_with('#') {
                    continue;
                }
                let next_indent = next_line.len() - next_line.trim_start().len();
                if next_indent <= indent {
                    break;
                }
                end = j + 1;
            }
            out.push(SymbolEntry {
                kind,
                name,
                signature: line.trim().to_string(),
                start_line: idx + 1,
                end_line: end,
            });
        }
    }
    out
}

fn extract_markdown(lines: &[&str]) -> Vec<SymbolEntry> {
    let mut headings: Vec<(usize, usize, String)> = Vec::new();
    let mut in_fence = false;
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if t.starts_with('#') {
            let level = t.chars().take_while(|&c| c == '#').count();
            if level <= 4 && t.chars().nth(level) == Some(' ') {
                headings.push((idx + 1, level, t.trim().to_string()));
            }
        }
    }
    let mut out = Vec::new();
    for (i, (start, level, title)) in headings.iter().enumerate() {
        let end = headings
            .iter()
            .skip(i + 1)
            .find(|(_, next_lvl, _)| *next_lvl <= *level)
            .map(|(next_start, _, _)| next_start.saturating_sub(1))
            .unwrap_or(lines.len());
        out.push(SymbolEntry {
            kind: "heading",
            name: title.trim_start_matches('#').trim().to_string(),
            signature: title.clone(),
            start_line: *start,
            end_line: end.max(*start),
        });
    }
    out
}

fn extract_json_top(lines: &[&str]) -> Vec<SymbolEntry> {
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    let re = KEY_RE.get_or_init(|| Regex::new(r#"^\s{1,4}"([^"]+)"\s*:"#).unwrap());
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            let name = caps.get(1).unwrap().as_str().to_string();
            let end = find_brace_block_end(lines, idx, false);
            out.push(SymbolEntry {
                kind: "key",
                name,
                signature: line.trim().to_string(),
                start_line: idx + 1,
                end_line: end,
            });
        }
    }
    out
}

fn extract_yaml_top(lines: &[&str]) -> Vec<SymbolEntry> {
    static YAML_RE: OnceLock<Regex> = OnceLock::new();
    let re = YAML_RE.get_or_init(|| Regex::new(r"^([A-Za-z0-9_.-]+)\s*:").unwrap());
    let mut keys: Vec<(usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            keys.push((idx + 1, caps.get(1).unwrap().as_str().to_string()));
        }
    }
    let mut out = Vec::new();
    for (i, (start, name)) in keys.iter().enumerate() {
        let end = keys
            .get(i + 1)
            .map(|(next_s, _)| next_s.saturating_sub(1))
            .unwrap_or(lines.len());
        out.push(SymbolEntry {
            kind: "key",
            name: name.clone(),
            signature: format!("{}:", name),
            start_line: *start,
            end_line: end.max(*start),
        });
    }
    out
}

fn extract_toml(lines: &[&str]) -> Vec<SymbolEntry> {
    static TOML_RE: OnceLock<Regex> = OnceLock::new();
    let re = TOML_RE.get_or_init(|| Regex::new(r"^\s*(\[\[?[^\]]+\]?\]?)\s*$").unwrap());
    let mut sections: Vec<(usize, String)> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            sections.push((idx + 1, caps.get(1).unwrap().as_str().to_string()));
        }
    }
    let mut out = Vec::new();
    for (i, (start, name)) in sections.iter().enumerate() {
        let end = sections
            .get(i + 1)
            .map(|(next_s, _)| next_s.saturating_sub(1))
            .unwrap_or(lines.len());
        out.push(SymbolEntry {
            kind: "section",
            name: name.clone(),
            signature: name.clone(),
            start_line: *start,
            end_line: end.max(*start),
        });
    }
    out
}

fn extract_markup_sfc(lines: &[&str]) -> Vec<SymbolEntry> {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    let tag_re = TAG_RE.get_or_init(|| {
        Regex::new(r"^\s*<(template|script|style|section|main|header|footer|nav)\b[^>]*>").unwrap()
    });
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = tag_re.captures(line) {
            let tag = caps.get(1).unwrap().as_str();
            let close_tag = format!("</{}>", tag);
            let mut end = idx + 1;
            for (j, l) in lines.iter().enumerate().skip(idx) {
                if l.contains(&close_tag) {
                    end = j + 1;
                    break;
                }
            }
            out.push(SymbolEntry {
                kind: "block",
                name: format!("<{}>", tag),
                signature: line.trim().to_string(),
                start_line: idx + 1,
                end_line: end,
            });
            if tag == "script" && end > idx + 1 {
                let inner = extract_brace_lang(&lines[idx..end], ts_js_patterns(), false);
                for mut sym in inner {
                    sym.start_line += idx;
                    sym.end_line += idx;
                    out.push(sym);
                }
            }
        }
    }
    out
}

fn extract_css(lines: &[&str]) -> Vec<SymbolEntry> {
    static CSS_RE: OnceLock<Regex> = OnceLock::new();
    let re = CSS_RE.get_or_init(|| {
        Regex::new(r"^\s*(@media\b[^{]+|@keyframes\s+[A-Za-z0-9_-]+|@mixin\s+[A-Za-z0-9_-]+|[.#a-zA-Z][^{;]{0,80})\s*\{")
            .unwrap()
    });
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim();
        if t.starts_with("/*") || t.starts_with('*') || t.starts_with("//") {
            continue;
        }
        if let Some(caps) = re.captures(line) {
            let name = caps.get(1).unwrap().as_str().trim().to_string();
            let end = find_brace_block_end(lines, idx, false);
            let kind = if name.starts_with('@') { "at-rule" } else { "rule" };
            out.push(SymbolEntry {
                kind,
                name: name.clone(),
                signature: name,
                start_line: idx + 1,
                end_line: end,
            });
        }
    }
    out
}

fn extract_sql(lines: &[&str]) -> Vec<SymbolEntry> {
    static SQL_RE: OnceLock<Regex> = OnceLock::new();
    let re = SQL_RE.get_or_init(|| {
        Regex::new(r"(?i)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+)?(?:UNIQUE\s+)?(TABLE|VIEW|INDEX|FUNCTION|PROCEDURE|TRIGGER)\s+(?:IF\s+NOT\s+EXISTS\s+)?([A-Za-z0-9_.\x22`]+)")
            .unwrap()
    });
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(line) {
            let kind_raw = caps.get(1).unwrap().as_str().to_ascii_lowercase();
            let kind: &'static str = match kind_raw.as_str() {
                "table" => "table",
                "view" => "view",
                "index" => "index",
                "function" => "function",
                "procedure" => "procedure",
                _ => "trigger",
            };
            let name = caps
                .get(2)
                .unwrap()
                .as_str()
                .trim_matches(|c| c == '"' || c == '`')
                .to_string();
            let mut end = idx + 1;
            for (j, l) in lines.iter().enumerate().skip(idx) {
                if l.contains(';') {
                    end = j + 1;
                    break;
                }
            }
            out.push(SymbolEntry {
                kind,
                name,
                signature: line.trim().to_string(),
                start_line: idx + 1,
                end_line: end,
            });
        }
    }
    out
}

use crate::cache::WorkspaceCache;
use crate::fs::fence::display_rel_path;
use crate::fs::PathFence;
use crate::output::{enforce_budget, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES};
use crate::search::git::run_readonly_git;
use aho_corasick::AhoCorasickBuilder;
use anyhow::{bail, Result};
use globset::{Glob, GlobSetBuilder};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const DEFAULT_MAX_RESULTS: usize = 50;
const MAX_QUERIES: usize = 20;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchQueryType {
    Text,
    Regex,
    Symbol,
    Related,
    Glob,
    FuzzyPath,
    GitReadonly,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchOutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SearchQuery {
    #[serde(rename = "type")]
    pub query_type: SearchQueryType,
    pub pattern: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub glob: Option<String>,
    #[serde(default)]
    pub output_mode: Option<SearchOutputMode>,
    #[serde(default)]
    pub case_sensitive: Option<bool>,
    #[serde(default)]
    pub context_lines: Option<usize>,
    #[serde(default)]
    pub enclosing_symbol: Option<bool>,
    #[serde(default)]
    pub max_results: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    pub queries: Vec<SearchQuery>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub text: String,
    pub raw_bytes: usize,
    pub final_bytes: usize,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
    pub query_count: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

/// Execute up to 20 heterogeneous search queries concurrently in-process.
pub async fn run_batch_search(
    req: SearchRequest,
    fence: &PathFence,
    cache: &Arc<WorkspaceCache>,
    spill_cfg: &SpillConfig,
) -> Result<SearchResult> {
    if req.queries.is_empty() {
        bail!("queries must contain at least 1 query");
    }
    if req.queries.len() > MAX_QUERIES {
        bail!("queries supports at most {} queries per call", MAX_QUERIES);
    }

    let base_cwd = fence.resolve_cwd(req.cwd.as_deref())?;
    cache.watch_root(&base_cwd);

    let (hits_before, misses_before, _) = cache.stats();

    let mut handles = Vec::with_capacity(req.queries.len());
    for (idx, q) in req.queries.into_iter().enumerate() {
        let cwd = base_cwd.clone();
        let fence_c = fence.clone();
        let cache_c = Arc::clone(cache);
        handles.push(tokio::task::spawn_blocking(move || {
            let rendered = execute_single_query(&q, &cwd, &fence_c, &cache_c);
            (idx, q, rendered)
        }));
    }

    let mut sections: Vec<(usize, String)> = Vec::with_capacity(handles.len());
    for h in handles {
        let (idx, q, res) = h.await?;
        let header = format!(
            "=== [Q{}] {:?}: {} ===",
            idx + 1,
            q.query_type,
            q.pattern
        );
        let body = match res {
            Ok(s) => s,
            Err(e) => format!("ERROR: {}", e),
        };
        sections.push((idx, format!("{}\n{}", header, body)));
    }
    sections.sort_by_key(|(idx, _)| *idx);
    let query_count = sections.len();
    let combined = sections
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("\n\n");

    let (hits_after, misses_after, _) = cache.stats();
    let cap = req
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .clamp(500, 64_000);
    let outcome = enforce_budget(&combined, cap, "search", false, spill_cfg);

    Ok(SearchResult {
        text: outcome.text,
        raw_bytes: outcome.raw_bytes,
        final_bytes: outcome.final_bytes,
        truncated: outcome.truncated,
        spill_path: outcome.spill_path,
        query_count,
        cache_hits: hits_after.saturating_sub(hits_before) as usize,
        cache_misses: misses_after.saturating_sub(misses_before) as usize,
    })
}

fn execute_single_query(
    q: &SearchQuery,
    base_cwd: &Path,
    fence: &PathFence,
    cache: &Arc<WorkspaceCache>,
) -> Result<String> {
    let target_root = match &q.path {
        Some(p) if !p.trim().is_empty() => fence.resolve_existing(base_cwd, p)?,
        _ => base_cwd.to_path_buf(),
    };
    let max_results = q.max_results.unwrap_or(DEFAULT_MAX_RESULTS).clamp(1, 200);

    match q.query_type {
        SearchQueryType::GitReadonly => run_readonly_git(&target_root, &q.pattern, max_results),
        SearchQueryType::Glob => run_glob_query(&target_root, base_cwd, q, max_results),
        SearchQueryType::FuzzyPath => run_fuzzy_path_query(&target_root, base_cwd, q, max_results),
        SearchQueryType::Related => run_related_query(&target_root, base_cwd, q, cache, max_results),
        SearchQueryType::Text | SearchQueryType::Regex | SearchQueryType::Symbol => {
            run_content_query(&target_root, base_cwd, q, cache, max_results)
        }
    }
}

fn collect_files(root: &Path, glob_filter: Option<&str>, skip_noisy: bool) -> Result<Vec<PathBuf>> {
    if root.is_file() {
        return Ok(vec![root.to_path_buf()]);
    }

    let globset = match glob_filter {
        Some(pat) if !pat.trim().is_empty() => {
            let mut b = GlobSetBuilder::new();
            for part in pat.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()) {
                let normalized = if !part.contains('/') && !part.contains('\\') {
                    format!("**/{}", part)
                } else {
                    part.to_string()
                };
                b.add(Glob::new(&normalized)?);
                if let Ok(g2) = Glob::new(part) {
                    b.add(g2);
                }
            }
            Some(b.build()?)
        }
        _ => None,
    };

    let mut files = Vec::new();
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) && skip_noisy {
                if let Some(name) = entry.file_name().to_str() {
                    if is_noisy_dir(name) {
                        return false;
                    }
                }
            }
            true
        })
        .build();

    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if skip_noisy && is_noisy_file(path) {
            continue;
        }
        if let Some(ref gs) = globset {
            let rel = path.strip_prefix(root).unwrap_or(path);
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if !gs.is_match(&rel_str) {
                continue;
            }
        }
        files.push(path.to_path_buf());
    }
    files.sort();
    Ok(files)
}

fn is_noisy_dir(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "node_modules"
            | ".git"
            | "dist"
            | "build"
            | "out"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".next"
            | ".nuxt"
            | ".cache"
            | ".parcel-cache"
            | ".turbo"
            | "coverage"
    )
}

fn is_noisy_file(path: &Path) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(n) => n.to_ascii_lowercase(),
        None => return false,
    };
    matches!(
        name.as_str(),
        "cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml" | "poetry.lock"
    ) || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || name.ends_with(".min.mjs")
        || name.ends_with(".map")
        || matches!(
            path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
            Some(
                "exe" | "dll" | "pdb" | "rlib" | "rmeta" | "lib" | "a" | "o" | "obj"
                | "so" | "dylib" | "wasm" | "png" | "jpg" | "jpeg" | "gif" | "webp"
                | "ico" | "pdf" | "zip" | "tar" | "gz" | "7z" | "woff" | "woff2" | "ttf"
            )
        )
}

fn run_glob_query(
    target_root: &Path,
    base_cwd: &Path,
    q: &SearchQuery,
    max_results: usize,
) -> Result<String> {
    let pat = if q.pattern.trim().is_empty() {
        "*"
    } else {
        q.pattern.trim()
    };
    let skip_noisy = !pat.contains("target") && !pat.contains("node_modules");
    let files = collect_files(target_root, Some(pat), skip_noisy)?;
    let total = files.len();
    let lines: Vec<String> = files
        .into_iter()
        .take(max_results)
        .map(|p| display_rel_path(base_cwd, &p))
        .collect();
    if lines.is_empty() {
        return Ok("(no matching files)".to_string());
    }
    let mut out = lines.join("\n");
    if total > max_results {
        out.push_str(&format!("\n... ({} more files)", total - max_results));
    }
    Ok(out)
}

fn run_fuzzy_path_query(
    target_root: &Path,
    base_cwd: &Path,
    q: &SearchQuery,
    max_results: usize,
) -> Result<String> {
    let tokens: Vec<String> = q
        .pattern
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.is_empty() {
        bail!("fuzzy_path requires a non-empty pattern");
    }
    let skip_noisy = !q.pattern.contains("target") && !q.pattern.contains("node_modules");
    let files = collect_files(target_root, q.glob.as_deref(), skip_noisy)?;
    let mut scored: Vec<(i32, String)> = Vec::new();
    for f in files {
        let rel = display_rel_path(base_cwd, &f);
        let lower = rel.to_ascii_lowercase();
        if tokens.iter().all(|t| lower.contains(t.as_str())) {
            let fname = f
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut score = 0i32;
            for t in &tokens {
                if fname.contains(t.as_str()) {
                    score += 10;
                }
                if fname == *t {
                    score += 20;
                }
            }
            score -= (rel.len() as i32) / 8;
            scored.push((score, rel));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = scored.len();
    if total == 0 {
        return Ok("(no matching paths)".to_string());
    }
    let mut out = scored
        .into_iter()
        .take(max_results)
        .map(|(_, r)| r)
        .collect::<Vec<_>>()
        .join("\n");
    if total > max_results {
        out.push_str(&format!("\n... ({} more matches)", total - max_results));
    }
    Ok(out)
}

fn run_content_query(
    target_root: &Path,
    base_cwd: &Path,
    q: &SearchQuery,
    cache: &Arc<WorkspaceCache>,
    max_results: usize,
) -> Result<String> {
    if q.pattern.is_empty() {
        bail!("search pattern cannot be empty");
    }
    let skip_noisy = q.glob.is_none() && q.path.as_ref().map(|p| !Path::new(p).is_file()).unwrap_or(true);
    let files = collect_files(target_root, q.glob.as_deref(), skip_noisy)?;

    let case_sensitive = q.case_sensitive.unwrap_or(true);
    let mode = q.output_mode.unwrap_or_default();
    let ctx_lines = q.context_lines.unwrap_or(0).min(10);
    let want_enclosing = q.enclosing_symbol.unwrap_or(false);

    enum Matcher {
        Literal(aho_corasick::AhoCorasick),
        Regex(regex::Regex),
        Symbol {
            word: regex::Regex,
            def: regex::Regex,
        },
    }

    let matcher = match q.query_type {
        SearchQueryType::Text => {
            let ac = AhoCorasickBuilder::new()
                .ascii_case_insensitive(!case_sensitive)
                .build([&q.pattern])?;
            Matcher::Literal(ac)
        }
        SearchQueryType::Regex => {
            let re = RegexBuilder::new(&q.pattern)
                .case_insensitive(!case_sensitive)
                .build()?;
            Matcher::Regex(re)
        }
        SearchQueryType::Symbol => {
            let esc = regex::escape(&q.pattern);
            let word = RegexBuilder::new(&format!(r"\b{}\b", esc))
                .case_insensitive(!case_sensitive)
                .build()?;
            let def = RegexBuilder::new(&format!(
                r"(?x)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:export\s+)?(?:default\s+)?(?:fn|struct|enum|trait|impl|type|const|static|mod|class|interface|function|def|func|var|let)\b.*\b{}\b",
                esc
            ))
            .case_insensitive(!case_sensitive)
            .build()?;
            Matcher::Symbol { word, def }
        }
        _ => unreachable!(),
    };

    let mut def_hits: Vec<String> = Vec::new();
    let mut ref_hits: Vec<String> = Vec::new();
    let mut file_hits: Vec<(String, usize)> = Vec::new();
    let mut total_matches = 0usize;

    for file in files {
        let cached = match cache.read_text(&file) {
            Ok(c) => c,
            Err(_) => continue,
        };
        // Skip likely binary files containing NUL bytes
        if cached.content.as_bytes().contains(&0) {
            continue;
        }

        let rel = display_rel_path(base_cwd, &file);
        let lines: Vec<&str> = cached.content.lines().collect();
        let mut count_in_file = 0usize;
        let mut cached_symbols: Option<Vec<crate::read::SymbolEntry>> = None;

        for (idx, line) in lines.iter().enumerate() {
            let (matched, is_def) = match &matcher {
                Matcher::Literal(ac) => (ac.is_match(line), false),
                Matcher::Regex(re) => (re.is_match(line), false),
                Matcher::Symbol { word, def } => {
                    if def.is_match(line) {
                        (true, true)
                    } else if word.is_match(line) {
                        (true, false)
                    } else {
                        (false, false)
                    }
                }
            };

            if matched {
                count_in_file += 1;
                total_matches += 1;

                if mode == SearchOutputMode::Content && (def_hits.len() + ref_hits.len()) < max_results * 2 {
                    let enclosing_tag = if want_enclosing {
                        let syms = cached_symbols.get_or_insert_with(|| {
                            crate::read::extract_symbols(&file, &cached.content)
                        });
                        let ln = idx + 1;
                        syms.iter()
                            .filter(|s| s.start_line <= ln && ln <= s.end_line)
                            .min_by_key(|s| s.end_line.saturating_sub(s.start_line))
                            .map(|s| format!(" [in {} {}]", s.kind, s.name))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };

                    let snippet = if ctx_lines == 0 {
                        format!("{}:{}{}: {}", rel, idx + 1, enclosing_tag, line.trim_end())
                    } else {
                        let start = idx.saturating_sub(ctx_lines);
                        let end = (idx + ctx_lines + 1).min(lines.len());
                        let mut block = Vec::with_capacity(end - start);
                        for (j, l) in lines[start..end].iter().enumerate() {
                            let ln = start + j + 1;
                            let marker = if start + j == idx { ">" } else { " " };
                            let tag = if start + j == idx { enclosing_tag.as_str() } else { "" };
                            block.push(format!("{}:{}{}{}: {}", rel, ln, marker, tag, l.trim_end()));
                        }
                        block.join("\n")
                    };
                    if is_def {
                        def_hits.push(snippet);
                    } else {
                        ref_hits.push(snippet);
                    }
                }
            }
        }

        if count_in_file > 0 {
            file_hits.push((rel, count_in_file));
        }
    }

    if total_matches == 0 {
        return Ok("(no matches)".to_string());
    }

    match mode {
        SearchOutputMode::FilesWithMatches => {
            let shown: Vec<String> = file_hits
                .iter()
                .take(max_results)
                .map(|(f, _)| f.clone())
                .collect();
            let mut out = shown.join("\n");
            if file_hits.len() > max_results {
                out.push_str(&format!("\n... ({} more files)", file_hits.len() - max_results));
            }
            Ok(out)
        }
        SearchOutputMode::Count => {
            let shown: Vec<String> = file_hits
                .iter()
                .take(max_results)
                .map(|(f, c)| format!("{}: {}", f, c))
                .collect();
            let mut out = shown.join("\n");
            out.push_str(&format!(
                "\n[total: {} matches across {} files]",
                total_matches,
                file_hits.len()
            ));
            Ok(out)
        }
        SearchOutputMode::Content => {
            let mut combined = def_hits;
            combined.extend(ref_hits);
            let shown: Vec<String> = combined.into_iter().take(max_results).collect();
            let mut out = shown.join("\n");
            if total_matches > shown.len() {
                out.push_str(&format!(
                    "\n... ({} more matches across {} files)",
                    total_matches - shown.len(),
                    file_hits.len()
                ));
            }
            Ok(out)
        }
    }
}

/// Find files related to a target file or module name:
/// (1) matching test/spec files (`*<stem>*test*`, `*<stem>*spec*`, `tests/*`),
/// (2) workspace files importing or referencing the module stem.
fn run_related_query(
    target_root: &Path,
    base_cwd: &Path,
    q: &SearchQuery,
    cache: &Arc<WorkspaceCache>,
    max_results: usize,
) -> Result<String> {
    let raw = q.pattern.trim();
    if raw.is_empty() {
        bail!("related query requires a target file path or module name");
    }

    let target_norm = raw.replace('\\', "/");
    let stem = Path::new(&target_norm)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&target_norm)
        .to_string();
    let stem_lower = stem.to_ascii_lowercase();

    let files = collect_files(target_root, q.glob.as_deref(), true)?;
    let import_re = RegexBuilder::new(&format!(
        r"(?x)(?:\b(?:use|mod|import|from|require|include)\b.*\b{}\b|[\x22'/]{}(?:\.[A-Za-z0-9]+)?[\x22'])",
        regex::escape(&stem),
        regex::escape(&stem)
    ))
    .build()?;

    let mut tests: Vec<String> = Vec::new();
    let mut importers: Vec<String> = Vec::new();
    let mut siblings: Vec<String> = Vec::new();

    for f in files {
        let rel = display_rel_path(base_cwd, &f);
        if rel == target_norm || rel.ends_with(&format!("/{}", target_norm)) {
            continue;
        }
        let rel_lower = rel.to_ascii_lowercase();
        let is_test_path = rel_lower.contains("test") || rel_lower.contains("spec");

        if is_test_path && rel_lower.contains(&stem_lower) {
            tests.push(rel);
            continue;
        }

        if let Ok(cached) = cache.read_text(&f) {
            if !cached.content.as_bytes().contains(&0) && import_re.is_match(&cached.content) {
                if is_test_path {
                    tests.push(rel);
                } else {
                    importers.push(rel);
                }
                continue;
            }
        }

        if let Some(parent) = Path::new(&target_norm).parent() {
            let parent_str = parent.to_string_lossy();
            if !parent_str.is_empty() && rel.starts_with(&format!("{}/", parent_str)) {
                siblings.push(rel);
            }
        }
    }

    let mut out = Vec::new();
    if !tests.is_empty() {
        out.push(format!(
            "[tests]\n{}",
            tests.into_iter().take(max_results / 2 + 1).collect::<Vec<_>>().join("\n")
        ));
    }
    if !importers.is_empty() {
        out.push(format!(
            "[importers/refs]\n{}",
            importers.into_iter().take(max_results).collect::<Vec<_>>().join("\n")
        ));
    }
    if out.is_empty() && !siblings.is_empty() {
        out.push(format!(
            "[siblings]\n{}",
            siblings.into_iter().take(10).collect::<Vec<_>>().join("\n")
        ));
    }

    if out.is_empty() {
        Ok(format!("(no related files found for '{}')", raw))
    } else {
        Ok(out.join("\n\n"))
    }
}

use anyhow::{bail, Result};
use std::path::Path;
use std::process::Command;

const ALLOWED_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "ls-files",
    "ls-tree",
    "blame",
    "shortlog",
    "describe",
    "tag",
    "remote",
    "grep",
    "rev-list",
    "cat-file",
];

const BLOCKED_GLOBAL_FLAGS: &[&str] = &[
    "-c",
    "--config-env",
    "--git-dir",
    "--work-tree",
    "--exec-path",
    "--upload-pack",
    "--receive-pack",
    "--ext-diff",
    "--textconv",
    "--output",
];

/// Parse a read-only git argument string (e.g., `"status --short"`) and reject any
/// mutating subcommands or dangerous flag/option injections.
pub fn validate_readonly_git_args(raw: &str) -> Result<Vec<String>> {
    let args = split_simple_args(raw)?;
    if args.is_empty() {
        bail!("git_readonly query requires a subcommand (e.g., 'status --short')");
    }

    let sub = args[0].as_str();
    if !ALLOWED_SUBCOMMANDS.contains(&sub) {
        bail!(
            "git subcommand '{}' is not allowed in read-only mode (allowed: {})",
            sub,
            ALLOWED_SUBCOMMANDS.join(", ")
        );
    }

    for arg in &args[1..] {
        let lower = arg.to_ascii_lowercase();
        for blocked in BLOCKED_GLOBAL_FLAGS {
            if lower == *blocked || lower.starts_with(&format!("{}=", blocked)) {
                bail!("git flag '{}' is blocked in read-only mode", arg);
            }
        }
        if lower == "-o" || lower.starts_with("-o=") {
            bail!("git output redirection flag '{}' is blocked in read-only mode", arg);
        }
        // Restrict potentially mutating subcommands to read-only listing flags
        match sub {
            "branch" => {
                if matches!(
                    lower.as_str(),
                    "-d" | "-m" | "-c" | "-f" | "--delete" | "--move" | "--copy" | "--force" | "--set-upstream-to" | "--unset-upstream" | "--edit-description"
                ) {
                    bail!("mutating 'git branch' flag '{}' is blocked", arg);
                }
            }
            "tag" => {
                if !arg.starts_with('-') || matches!(lower.as_str(), "-d" | "-a" | "-s" | "-f" | "--delete" | "--annotate" | "--sign" | "--force") {
                    if !matches!(lower.as_str(), "-l" | "--list" | "-n" | "--sort") && !lower.starts_with("--sort=") && !lower.starts_with("--points-at") && !lower.starts_with("--contains") {
                        bail!("'git tag' only allows read-only listing flags in git_readonly mode");
                    }
                }
            }
            "remote" => {
                if !matches!(lower.as_str(), "-v" | "--verbose" | "show" | "get-url") {
                    bail!("'git remote' only allows -v/--verbose/show/get-url in git_readonly mode");
                }
            }
            _ => {}
        }
    }

    // Ensure `git tag` without flags defaults to `--list`
    let is_tag = sub == "tag";
    let mut final_args = args;
    if is_tag && final_args.len() == 1 {
        final_args.push("--list".to_string());
    }
    Ok(final_args)
}

pub fn run_readonly_git(cwd: &Path, raw: &str, max_lines: usize) -> Result<String> {
    let args = validate_readonly_git_args(raw)?;
    let output = Command::new("git")
        .arg("--no-pager")
        .args(&args)
        .current_dir(cwd)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output();

    match output {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !out.status.success() {
                let msg = if stderr.trim().is_empty() {
                    stdout.trim().to_string()
                } else {
                    stderr.trim().to_string()
                };
                bail!("git {} failed: {}", args.join(" "), msg);
            }
            let lines: Vec<&str> = stdout.lines().take(max_lines).collect();
            let total = stdout.lines().count();
            let mut res = lines.join("\n");
            if total > max_lines {
                res.push_str(&format!("\n... ({} more lines omitted)", total - max_lines));
            }
            if res.is_empty() {
                Ok("(clean / no output)".to_string())
            } else {
                Ok(res)
            }
        }
        Err(e) => bail!("failed to execute git: {}", e),
    }
}

fn split_simple_args(input: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if ch == '\\' && q == '"' {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                ';' | '|' | '&' | '>' | '<' | '`' | '$' => {
                    bail!("shell metacharacter '{}' is not allowed in git_readonly pattern", ch);
                }
                _ => cur.push(ch),
            },
        }
    }
    if quote.is_some() {
        bail!("unterminated quote in git_readonly pattern");
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok(out)
}

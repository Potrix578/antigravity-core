use crate::output::spill::floor_char_boundary;
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MAX_SNAPSHOT_BYTES: usize = 1_500;
const SNAPSHOT_BUDGET_MS: u64 = 250;

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct HookInput {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    workspace_paths: Vec<String>,
}

/// Fail-open `SessionStart` hook handler emitting strict Antigravity protojson
/// (`{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}`), capped at <= 1,500 B.
pub fn run_session_start_hook(stdin_json: &str) -> String {
    let parsed: HookInput = match serde_json::from_str(stdin_json) {
        Ok(p) => p,
        Err(_) => return "{}".to_string(),
    };

    let target_dir = parsed
        .cwd
        .filter(|s| !s.trim().is_empty())
        .or_else(|| parsed.workspace_paths.into_iter().next())
        .map(PathBuf::from);

    let Some(dir) = target_dir else {
        return "{}".to_string();
    };
    if !dir.is_dir() {
        return "{}".to_string();
    }

    match build_workspace_snapshot(&dir) {
        Some(msg) if !msg.is_empty() => json!({
            "injectSteps": [{
                "systemMessage": {
                    "systemMessage": msg
                }
            }]
        })
        .to_string(),
        _ => "{}".to_string(),
    }
}

pub fn build_workspace_snapshot(root: &Path) -> Option<String> {
    let start = Instant::now();
    let deadline = Duration::from_millis(SNAPSHOT_BUDGET_MS);

    let mut lines = Vec::new();
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    lines.push(format!("[antigravity-core snapshot: {}]", name));

    // Detected manifests
    let manifests = [
        "Cargo.toml",
        "package.json",
        "pyproject.toml",
        "go.mod",
        "Makefile",
        "CMakeLists.txt",
    ];
    let found_manifests: Vec<&str> = manifests
        .iter()
        .copied()
        .filter(|m| root.join(m).is_file())
        .collect();
    if !found_manifests.is_empty() {
        lines.push(format!("manifests: {}", found_manifests.join(", ")));
    }

    // Best-effort git summary (skipped cleanly if git unavailable or not a repo)
    if start.elapsed() < deadline && root.join(".git").exists() {
        if let Some(branch) = quick_git(root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
            let status = quick_git(root, &["status", "--short"]).unwrap_or_default();
            let dirty_count = status.lines().count();
            lines.push(format!("git: branch={} dirty={}", branch.trim(), dirty_count));
            if let Some(log) = quick_git(root, &["log", "-n", "3", "--oneline"]) {
                let commits: Vec<&str> = log.lines().take(3).collect();
                if !commits.is_empty() {
                    lines.push(format!("recent: {}", commits.join(" | ")));
                }
            }
        }
    }

    // 2-level shallow layout with strict deadline check
    if start.elapsed() < deadline {
        let mut tree = Vec::new();
        if let Ok(rd) = std::fs::read_dir(root) {
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries.into_iter().take(24) {
                if start.elapsed() >= deadline {
                    break;
                }
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.starts_with('.')
                    || matches!(
                        fname.as_str(),
                        "target" | "node_modules" | "dist" | "build" | "__pycache__" | ".git"
                    )
                {
                    continue;
                }
                let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if is_dir {
                    let mut subs = Vec::new();
                    if let Ok(sub_rd) = std::fs::read_dir(entry.path()) {
                        let mut sub_entries: Vec<_> = sub_rd.flatten().collect();
                        sub_entries.sort_by_key(|e| e.file_name());
                        for se in sub_entries.into_iter().take(6) {
                            let sname = se.file_name().to_string_lossy().to_string();
                            if !sname.starts_with('.') {
                                subs.push(sname);
                            }
                        }
                    }
                    if subs.is_empty() {
                        tree.push(format!("{}/", fname));
                    } else {
                        tree.push(format!("{}/[{}]", fname, subs.join(",")));
                    }
                } else {
                    tree.push(fname);
                }
            }
        }
        if !tree.is_empty() {
            lines.push(format!("layout: {}", tree.join(" ")));
        }
    }

    let mut out = lines.join("\n");
    if out.len() > MAX_SNAPSHOT_BYTES {
        let cut = floor_char_boundary(&out, MAX_SNAPSHOT_BYTES - 4);
        out.truncate(cut);
        out.push_str("\n...");
    }
    Some(out)
}

fn quick_git(root: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("--no-pager")
        .args(args)
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

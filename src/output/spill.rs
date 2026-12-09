use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_SPILL_BYTES: usize = 2 * 1024 * 1024; // 2 MiB per spill file
const MAX_SPILL_FILES: usize = 20;

static SPILL_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct SpillConfig {
    pub enabled: bool,
    pub dir: PathBuf,
}

impl Default for SpillConfig {
    fn default() -> Self {
        let enabled = match std::env::var("AGCORE_SPILL") {
            Ok(v) => !matches!(v.to_lowercase().as_str(), "0" | "false" | "off" | "no"),
            Err(_) => true,
        };
        let dir = default_cache_dir().join("spills");
        Self { enabled, dir }
    }
}

pub fn default_cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("AGCORE_CACHE_DIR") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("antigravity-core");
        }
    }
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        return PathBuf::from(home).join(".gemini").join("cache").join("antigravity-core");
    }
    std::env::temp_dir().join("antigravity-core")
}

/// Atomically write full untruncated output to a spill file so no diagnostic context is lost.
pub fn write_spill(cfg: &SpillConfig, label: &str, raw: &str) -> Result<Option<PathBuf>> {
    if !cfg.enabled {
        return Ok(None);
    }
    std::fs::create_dir_all(&cfg.dir)?;

    let safe_label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(32)
        .collect();
    let seq = SPILL_COUNTER.fetch_add(1, Ordering::Relaxed);
    let ts = chrono::Utc::now().timestamp_millis();
    let pid = std::process::id();
    let file_name = format!("agcore-{}-{}-{}-{}.txt", safe_label, ts, pid, seq);
    let target = cfg.dir.join(&file_name);
    let tmp = cfg.dir.join(format!(".{}.tmp", file_name));

    // Cap single spill file at 2 MiB on a valid UTF-8 boundary
    let payload = if raw.len() > MAX_SPILL_BYTES {
        let end = floor_char_boundary(raw, MAX_SPILL_BYTES);
        &raw[..end]
    } else {
        raw
    };

    std::fs::write(&tmp, payload.as_bytes())?;
    std::fs::rename(&tmp, &target)?;

    let _ = rotate_spills(&cfg.dir, MAX_SPILL_FILES);
    Ok(Some(target))
}

fn rotate_spills(dir: &Path, max_files: usize) -> Result<()> {
    let mut entries: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        entries.push((mtime, path));
    }
    if entries.len() <= max_files {
        return Ok(());
    }
    entries.sort_by_key(|(t, _)| *t);
    let to_remove = entries.len() - max_files;
    for (_, path) in entries.into_iter().take(to_remove) {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

pub fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

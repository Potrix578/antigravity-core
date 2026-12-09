use anyhow::{bail, Context, Result};
use std::path::{Component, Path, PathBuf};

/// Enforces optional workspace root boundaries on read/search/cwd operations.
///
/// When `root` is configured (`--root` or `AGCORE_ROOT`), all resolved paths must
/// stay within the canonicalized root directory, blocking `..` traversal, out-of-root
/// absolute paths, and symlink/junction escapes.
#[derive(Debug, Clone)]
pub struct PathFence {
    root: Option<PathBuf>,
}

impl PathFence {
    pub fn unrestricted() -> Self {
        Self { root: None }
    }

    pub fn new(root: Option<PathBuf>) -> Result<Self> {
        let canonical = match root {
            Some(r) => {
                let c = std::fs::canonicalize(&r)
                    .with_context(|| format!("failed to canonicalize root: {}", r.display()))?;
                Some(normalize_win_prefix(c))
            }
            None => None,
        };
        Ok(Self { root: canonical })
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Resolve a base working directory (`cwd`) against the fence.
    pub fn resolve_cwd(&self, requested_cwd: Option<&str>) -> Result<PathBuf> {
        let candidate = match requested_cwd {
            Some(s) if !s.trim().is_empty() => {
                let p = PathBuf::from(s);
                if p.is_absolute() {
                    p
                } else if let Some(ref root) = self.root {
                    root.join(p)
                } else {
                    std::env::current_dir()?.join(p)
                }
            }
            _ => {
                if let Some(ref root) = self.root {
                    root.clone()
                } else {
                    std::env::current_dir()?
                }
            }
        };

        let canonical = std::fs::canonicalize(&candidate)
            .with_context(|| format!("invalid working directory: {}", candidate.display()))?;
        let canonical = normalize_win_prefix(canonical);

        if !canonical.is_dir() {
            bail!("working directory is not a directory: {}", canonical.display());
        }
        self.assert_within_root(&canonical)?;
        Ok(canonical)
    }

    /// Resolve a file or directory path relative to `cwd`, enforcing `--root` if set.
    pub fn resolve_existing(&self, cwd: &Path, target: &str) -> Result<PathBuf> {
        let raw = Path::new(target);
        if self.root.is_some() && !raw.is_absolute() {
            // Fast check for obvious traversal before touching disk
            let joined = lexically_normalize(&cwd.join(raw));
            if let Some(ref root) = self.root {
                if !starts_with_path(&joined, root) {
                    bail!(
                        "path escapes configured root boundary: {}",
                        target
                    );
                }
            }
        }

        let candidate = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            cwd.join(raw)
        };

        let canonical = std::fs::canonicalize(&candidate)
            .with_context(|| format!("path does not exist or cannot be accessed: {}", target))?;
        let canonical = normalize_win_prefix(canonical);
        self.assert_within_root(&canonical)?;
        Ok(canonical)
    }

    /// Verify an already-canonicalized path is within `--root` (if configured).
    pub fn assert_within_root(&self, canonical: &Path) -> Result<()> {
        if let Some(ref root) = self.root {
            let norm = normalize_win_prefix(canonical.to_path_buf());
            if !starts_with_path(&norm, root) {
                bail!(
                    "access denied: '{}' is outside root '{}'",
                    norm.display(),
                    root.display()
                );
            }
        }
        Ok(())
    }
}

/// Strip Windows extended-length prefix `\\?\` for consistent comparisons and display.
pub fn normalize_win_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{}", stripped));
            }
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                return PathBuf::from(stripped);
            }
        }
    }
    path
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    normalize_win_prefix(out)
}

fn starts_with_path(candidate: &Path, root: &Path) -> bool {
    #[cfg(windows)]
    {
        let c = candidate.to_string_lossy().to_lowercase();
        let r = root.to_string_lossy().to_lowercase();
        let r_trimmed = r.trim_end_matches(['\\', '/']);
        if c == r_trimmed {
            return true;
        }
        let prefix = format!("{}\\", r_trimmed);
        c.starts_with(&prefix) || c.starts_with(&format!("{}/", r_trimmed))
    }
    #[cfg(not(windows))]
    {
        candidate.starts_with(root)
    }
}

/// Convert a path to a clean forward-slash relative display path when under `base`.
pub fn display_rel_path(base: &Path, full: &Path) -> String {
    let full_norm = normalize_win_prefix(full.to_path_buf());
    let base_norm = normalize_win_prefix(base.to_path_buf());
    if let Ok(rel) = full_norm.strip_prefix(&base_norm) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() {
            ".".to_string()
        } else {
            s
        }
    } else {
        full_norm.to_string_lossy().replace('\\', "/")
    }
}

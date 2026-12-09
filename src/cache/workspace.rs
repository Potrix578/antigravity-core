use anyhow::Result;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

const DEFAULT_MAX_BYTES: usize = 64 * 1024 * 1024; // 64 MiB
const SHARD_COUNT: usize = 16;

#[derive(Debug, Clone)]
pub struct CachedText {
    pub content: Arc<str>,
    pub lossy_decoded: bool,
    pub mtime: Option<SystemTime>,
    pub size: u64,
    pub from_cache: bool,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    content: Arc<str>,
    lossy_decoded: bool,
    mtime: Option<SystemTime>,
    size: u64,
    last_access: u64,
}

#[derive(Default)]
struct Shard {
    entries: HashMap<PathBuf, CacheEntry>,
}

/// 16-way sharded bounded RAM file cache with metadata-validated reads and optional
/// live OS invalidation on Windows (`ReadDirectoryChangesW`).
pub struct WorkspaceCache {
    enabled: bool,
    max_bytes: usize,
    shards: Vec<RwLock<Shard>>,
    current_bytes: AtomicU64,
    clock: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    watched_roots: Mutex<HashMap<PathBuf, Arc<AtomicU64>>>,
}

impl std::fmt::Debug for WorkspaceCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceCache")
            .field("enabled", &self.enabled)
            .field("max_bytes", &self.max_bytes)
            .field("current_bytes", &self.current_bytes.load(Ordering::Relaxed))
            .finish()
    }
}

impl WorkspaceCache {
    pub fn new(enabled: bool, max_bytes: usize) -> Arc<Self> {
        let mut shards = Vec::with_capacity(SHARD_COUNT);
        for _ in 0..SHARD_COUNT {
            shards.push(RwLock::new(Shard::default()));
        }
        Arc::new(Self {
            enabled,
            max_bytes: max_bytes.max(1024 * 1024),
            shards,
            current_bytes: AtomicU64::new(0),
            clock: AtomicU64::new(1),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            watched_roots: Mutex::new(HashMap::new()),
        })
    }

    pub fn from_env() -> Arc<Self> {
        let disabled = std::env::var("AGCORE_NO_CACHE")
            .map(|v| matches!(v.to_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        Self::new(!disabled, DEFAULT_MAX_BYTES)
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.current_bytes.load(Ordering::Relaxed),
        )
    }

    /// Start a background OS directory watcher for `root` (best-effort; falls back cleanly).
    pub fn watch_root(self: &Arc<Self>, root: &Path) {
        if !self.enabled {
            return;
        }
        let canonical = match std::fs::canonicalize(root) {
            Ok(c) => c,
            Err(_) => return,
        };
        let mut guard = self.watched_roots.lock();
        if guard.contains_key(&canonical) {
            return;
        }
        let gen = Arc::new(AtomicU64::new(0));
        guard.insert(canonical.clone(), Arc::clone(&gen));
        drop(guard);

        #[cfg(windows)]
        {
            let cache = Arc::clone(self);
            std::thread::Builder::new()
                .name("agcore-fs-watch".to_string())
                .spawn(move || {
                    watch_windows_dir(cache, canonical, gen);
                })
                .ok();
        }
    }

    /// Read a UTF-8 or fallback-encoded text file through the cache.
    /// Always validates file size + mtime so external modifications are never stale.
    pub fn read_text(&self, path: &Path) -> Result<CachedText> {
        let meta = std::fs::metadata(path)?;
        let size = meta.len();
        let mtime = meta.modified().ok();

        if !self.enabled || size > (self.max_bytes / 4) as u64 {
            let (content, lossy) = decode_file_bytes(&std::fs::read(path)?);
            return Ok(CachedText {
                content: Arc::from(content),
                lossy_decoded: lossy,
                mtime,
                size,
                from_cache: false,
            });
        }

        let shard_idx = shard_for(path);
        {
            let shard = self.shards[shard_idx].read();
            if let Some(entry) = shard.entries.get(path) {
                if entry.size == size && entry.mtime == mtime {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return Ok(CachedText {
                        content: Arc::clone(&entry.content),
                        lossy_decoded: entry.lossy_decoded,
                        mtime: entry.mtime,
                        size: entry.size,
                        from_cache: true,
                    });
                }
            }
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let raw = std::fs::read(path)?;
        let (decoded, lossy) = decode_file_bytes(&raw);
        let content: Arc<str> = Arc::from(decoded);
        let byte_len = content.len() as u64;
        let tick = self.clock.fetch_add(1, Ordering::Relaxed);

        {
            let mut shard = self.shards[shard_idx].write();
            if let Some(old) = shard.entries.insert(
                path.to_path_buf(),
                CacheEntry {
                    content: Arc::clone(&content),
                    lossy_decoded: lossy,
                    mtime,
                    size,
                    last_access: tick,
                },
            ) {
                self.current_bytes
                    .fetch_sub(old.content.len() as u64, Ordering::Relaxed);
            }
            self.current_bytes.fetch_add(byte_len, Ordering::Relaxed);
        }

        if self.current_bytes.load(Ordering::Relaxed) as usize > self.max_bytes {
            self.evict_oldest_in_shard(shard_idx);
        }

        Ok(CachedText {
            content,
            lossy_decoded: lossy,
            mtime,
            size,
            from_cache: false,
        })
    }

    pub fn invalidate_path(&self, path: &Path) {
        let shard_idx = shard_for(path);
        let mut shard = self.shards[shard_idx].write();
        if let Some(old) = shard.entries.remove(path) {
            self.current_bytes
                .fetch_sub(old.content.len() as u64, Ordering::Relaxed);
        }
    }

    pub fn invalidate_prefix(&self, root: &Path) {
        for shard_lock in &self.shards {
            let mut shard = shard_lock.write();
            let mut removed_bytes = 0u64;
            shard.entries.retain(|k, v| {
                if k.starts_with(root) {
                    removed_bytes += v.content.len() as u64;
                    false
                } else {
                    true
                }
            });
            if removed_bytes > 0 {
                self.current_bytes
                    .fetch_sub(removed_bytes, Ordering::Relaxed);
            }
        }
    }

    fn evict_oldest_in_shard(&self, shard_idx: usize) {
        let mut shard = self.shards[shard_idx].write();
        if shard.entries.len() < 2 {
            return;
        }
        let mut by_age: Vec<(u64, PathBuf)> = shard
            .entries
            .iter()
            .map(|(k, v)| (v.last_access, k.clone()))
            .collect();
        by_age.sort_by_key(|(ts, _)| *ts);
        let drop_count = (by_age.len() / 4).max(1);
        let mut freed = 0u64;
        for (_, key) in by_age.into_iter().take(drop_count) {
            if let Some(old) = shard.entries.remove(&key) {
                freed += old.content.len() as u64;
            }
        }
        if freed > 0 {
            self.current_bytes.fetch_sub(freed, Ordering::Relaxed);
        }
    }
}

fn shard_for(path: &Path) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    (h.finish() as usize) % SHARD_COUNT
}

/// Zero-copy fast path for valid UTF-8, with BOM handling and encoding_rs fallback for
/// UTF-16 or legacy Windows codepages.
pub fn decode_file_bytes(bytes: &[u8]) -> (String, bool) {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(&bytes[3..]) {
            return (s.to_string(), false);
        }
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), false);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, had_errors) = encoding_rs::UTF_16LE.decode(&bytes[2..]);
        return (cow.into_owned(), had_errors);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, had_errors) = encoding_rs::UTF_16BE.decode(&bytes[2..]);
        return (cow.into_owned(), had_errors);
    }
    if let Ok(enc_name) = std::env::var("AGCORE_FALLBACK_ENCODING") {
        if let Some(enc) = encoding_rs::Encoding::for_label(enc_name.trim().as_bytes()) {
            let (cow, _, had_errors) = enc.decode(bytes);
            return (cow.into_owned(), had_errors);
        }
    }
    let (cow, _, had_errors) = encoding_rs::WINDOWS_1252.decode(bytes);
    (cow.into_owned(), had_errors)
}

#[cfg(windows)]
fn watch_windows_dir(cache: Arc<WorkspaceCache>, root: PathBuf, gen: Arc<AtomicU64>) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_EXISTING,
    };

    let wide: Vec<u16> = OsStr::new(&root)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        return;
    }

    let mut buffer = vec![0u8; 32 * 1024];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_CREATION;

    loop {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr() as *mut _,
                buffer.len() as u32,
                1, // recursive
                filter,
                &mut bytes_returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if ok == 0 {
            break;
        }
        gen.fetch_add(1, Ordering::Relaxed);
        cache.invalidate_prefix(&root);
    }

    unsafe {
        CloseHandle(handle);
    }
}

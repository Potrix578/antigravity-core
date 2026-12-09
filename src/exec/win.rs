use anyhow::{Context, Result};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const ORPHAN_PIPE_GRACE_MS: u64 = 150;

#[derive(Debug, Clone)]
pub struct SpawnedOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub orphan_pipes_closed: bool,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
}

/// Execute a single non-interactive command with timeout enforcement, `CI=1` default
/// (unless explicitly overridden in the command or environment), and Windows Job Object
/// orphan-pipe recovery (150 ms grace after root process exit).
pub fn execute_command(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    inject_ci: bool,
) -> Result<SpawnedOutput> {
    let start = Instant::now();
    let mut cmd = build_command(command, cwd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if inject_ci && std::env::var_os("CI").is_none() && !command_overrides_ci(command) {
        cmd.env("CI", "1");
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn command: {}", command))?;

    #[cfg(windows)]
    let job = WindowsJobGuard::attach(&child);

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let (tx_out, rx_out) = mpsc::channel();
    let (tx_err, rx_err) = mpsc::channel();

    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stdout_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx_out.send(buf);
    });

    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = stderr_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        let _ = tx_err.send(buf);
    });

    let mut timed_out = false;
    let mut exit_code: Option<i32> = None;

    loop {
        match child.try_wait()? {
            Some(status) => {
                exit_code = status.code();
                break;
            }
            None => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    #[cfg(windows)]
                    if let Some(ref j) = job {
                        j.terminate();
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    // Drain pipes with a 150 ms grace period after root process exit.
    // If a detached child inherited stdout/stderr handles, terminate the Job Object
    // so pipes reach EOF immediately instead of stalling for 25-60 seconds.
    let mut orphan_pipes_closed = false;
    let grace = Duration::from_millis(ORPHAN_PIPE_GRACE_MS);

    let out_bytes = match rx_out.recv_timeout(grace) {
        Ok(b) => b,
        Err(_) => {
            orphan_pipes_closed = true;
            #[cfg(windows)]
            if let Some(ref j) = job {
                j.terminate();
            }
            rx_out
                .recv_timeout(Duration::from_millis(200))
                .unwrap_or_default()
        }
    };

    let err_bytes = match rx_err.recv_timeout(Duration::from_millis(50)) {
        Ok(b) => b,
        Err(_) => {
            orphan_pipes_closed = true;
            #[cfg(windows)]
            if let Some(ref j) = job {
                j.terminate();
            }
            rx_err
                .recv_timeout(Duration::from_millis(200))
                .unwrap_or_default()
        }
    };

    let (stdout, _) = crate::cache::workspace::decode_file_bytes(&out_bytes);
    let (stderr, _) = crate::cache::workspace::decode_file_bytes(&err_bytes);

    Ok(SpawnedOutput {
        exit_code,
        timed_out,
        orphan_pipes_closed,
        stdout,
        stderr,
        duration_ms: start.elapsed().as_millis() as u64,
    })
}

fn command_overrides_ci(command: &str) -> bool {
    let trimmed = command.trim_start();
    trimmed.starts_with("CI=")
        || trimmed.contains("set \"CI=")
        || trimmed.contains("set CI=")
        || trimmed.contains("$env:CI")
}

#[cfg(windows)]
fn build_command(command: &str, cwd: &Path) -> Command {
    // Unwrap trivial PowerShell wrappers around simple commands to avoid ~120ms PS startup
    let unwrapped = unwrap_trivial_powershell(command).unwrap_or(command);
    if let Some((prog, args)) = try_direct_spawn_args(unwrapped) {
        let mut c = Command::new(prog);
        c.args(args).current_dir(cwd);
        return c;
    }
    let mut c = Command::new("cmd.exe");
    c.args(["/d", "/s", "/c", unwrapped]).current_dir(cwd);
    c
}

#[cfg(not(windows))]
fn build_command(command: &str, cwd: &Path) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", command]).current_dir(cwd);
    c
}

#[cfg(windows)]
fn unwrap_trivial_powershell(command: &str) -> Option<&str> {
    let trimmed = command.trim();
    for prefix in [
        "powershell -NoProfile -Command ",
        "powershell -Command ",
        "pwsh -NoProfile -Command ",
        "pwsh -Command ",
    ] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let inner = rest.trim();
            if (inner.starts_with('"') && inner.ends_with('"'))
                || (inner.starts_with('\'') && inner.ends_with('\''))
            {
                let unquoted = &inner[1..inner.len() - 1];
                if !unquoted.contains('$') && !unquoted.contains('|') {
                    return Some(unquoted);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
fn try_direct_spawn_args(command: &str) -> Option<(String, Vec<String>)> {
    // Only bypass cmd.exe for plain allowlisted binaries with no shell operators
    if command
        .chars()
        .any(|c| matches!(c, '|' | '&' | ';' | '>' | '<' | '%' | '^' | '`' | '\n' | '\r'))
    {
        return None;
    }
    let parts = split_simple(command)?;
    let first = parts.first()?;
    let lower = first.to_ascii_lowercase();
    let allow = [
        "git", "cargo", "rustc", "rustfmt", "rg", "node", "python", "python3", "pytest", "go",
        "dotnet",
    ];
    if allow.contains(&lower.as_str()) {
        Some((first.clone(), parts[1..].to_vec()))
    } else {
        None
    }
}

#[cfg(windows)]
fn split_simple(input: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => quote = Some(ch),
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(ch),
            },
        }
    }
    if quote.is_some() {
        return None;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Some(out)
}

#[cfg(windows)]
struct WindowsJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WindowsJobGuard {
    fn attach(child: &std::process::Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok_info = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok_info == 0 {
                CloseHandle(job);
                return None;
            }
            let proc_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            if AssignProcessToJobObject(job, proc_handle) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { handle: job })
        }
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe {
            let _ = TerminateJobObject(self.handle, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

use crate::exec::win::{execute_command, SpawnedOutput};
use crate::fs::PathFence;
use crate::output::{
    enforce_budget, fold_head_tail, strip_ansi, SpillConfig, DEFAULT_MAX_OUTPUT_BYTES,
};
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const MAX_JOBS: usize = 12;
const MAX_TOTAL_BUDGET_SEC: u64 = 150;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BatchOutputMode {
    #[default]
    Compact,
    Full,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecJob {
    #[serde(default)]
    pub id: Option<String>,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchExecRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    pub commands: Vec<ExecJob>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub timeout_sec: Option<u64>,
    #[serde(default)]
    pub output_mode: Option<BatchOutputMode>,
    #[serde(default)]
    pub fail_fast: Option<bool>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ExecJobOutcome {
    pub id: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub skipped: bool,
    pub skip_reason: Option<String>,
    pub orphan_pipes_closed: bool,
    pub duration_ms: u64,
    pub combined_output: String,
}

#[derive(Debug, Clone)]
pub struct BatchExecResult {
    pub text: String,
    pub raw_bytes: usize,
    pub final_bytes: usize,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
    pub job_count: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub total_duration_ms: u64,
    pub outcomes: Vec<ExecJobOutcome>,
}

/// Execute 1–12 commands concurrently or as a dependency DAG (`after`), enforcing
/// bounded concurrency, shared timeout budget, and Head-Tail folded compact output.
pub async fn run_batch_exec(
    req: BatchExecRequest,
    fence: &PathFence,
    spill_cfg: &SpillConfig,
) -> Result<BatchExecResult> {
    if req.commands.is_empty() {
        bail!("commands must contain at least 1 job");
    }
    if req.commands.len() > MAX_JOBS {
        bail!("commands supports at most {} jobs per call", MAX_JOBS);
    }

    let base_cwd = fence.resolve_cwd(req.cwd.as_deref())?;
    let concurrency = req.concurrency.unwrap_or(4).clamp(1, 8);
    let default_timeout_sec = req.timeout_sec.unwrap_or(45).clamp(1, MAX_TOTAL_BUDGET_SEC);
    let output_mode = req.output_mode.unwrap_or_default();
    let fail_fast = req.fail_fast.unwrap_or(false);

    // Assign stable IDs and validate DAG references & acyclicity
    let mut jobs: Vec<(String, ExecJob, PathBuf)> = Vec::with_capacity(req.commands.len());
    let mut id_set = HashSet::new();
    for (idx, job) in req.commands.into_iter().enumerate() {
        let id = job
            .id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("job{}", idx + 1));
        if !id_set.insert(id.clone()) {
            bail!("duplicate job id '{}'", id);
        }
        let job_cwd = match &job.cwd {
            Some(c) if !c.trim().is_empty() => fence.resolve_existing(&base_cwd, c)?,
            _ => base_cwd.clone(),
        };
        jobs.push((id, job, job_cwd));
    }

    for (id, job, _) in &jobs {
        for dep in &job.after {
            if !id_set.contains(dep) {
                bail!("job '{}' depends on unknown job '{}'", id, dep);
            }
            if dep == id {
                bail!("job '{}' cannot depend on itself", id);
            }
        }
    }
    validate_acyclic(&jobs)?;

    let batch_start = Instant::now();
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut outcomes_map: HashMap<String, ExecJobOutcome> = HashMap::new();
    let mut remaining: Vec<usize> = (0..jobs.len()).collect();
    let mut any_failed = false;

    while !remaining.is_empty() {
        let mut ready_indices = Vec::new();
        let mut next_remaining = Vec::new();

        for idx in remaining {
            let (_, ref job, _) = jobs[idx];
            if job.after.iter().all(|dep| outcomes_map.contains_key(dep)) {
                ready_indices.push(idx);
            } else {
                next_remaining.push(idx);
            }
        }

        if ready_indices.is_empty() {
            bail!("DAG scheduling deadlock detected");
        }

        let mut handles = Vec::new();
        for idx in ready_indices {
            let (id, job, job_cwd) = jobs[idx].clone();

            // Check if a dependency failed or fail_fast was triggered
            let failed_dep = job.after.iter().find(|dep| {
                outcomes_map
                    .get(*dep)
                    .map(|o| o.skipped || o.timed_out || o.exit_code != Some(0))
                    .unwrap_or(false)
            });

            if let Some(dep) = failed_dep {
                outcomes_map.insert(
                    id.clone(),
                    ExecJobOutcome {
                        id,
                        command: job.command,
                        exit_code: None,
                        timed_out: false,
                        skipped: true,
                        skip_reason: Some(format!("dependency '{}' did not succeed", dep)),
                        orphan_pipes_closed: false,
                        duration_ms: 0,
                        combined_output: String::new(),
                    },
                );
                continue;
            }

            if fail_fast && any_failed {
                outcomes_map.insert(
                    id.clone(),
                    ExecJobOutcome {
                        id,
                        command: job.command,
                        exit_code: None,
                        timed_out: false,
                        skipped: true,
                        skip_reason: Some("fail_fast triggered by earlier failure".to_string()),
                        orphan_pipes_closed: false,
                        duration_ms: 0,
                        combined_output: String::new(),
                    },
                );
                continue;
            }

            let elapsed_sec = batch_start.elapsed().as_secs();
            let budget_left = MAX_TOTAL_BUDGET_SEC.saturating_sub(elapsed_sec).max(1);
            let job_timeout = Duration::from_secs(
                job.timeout_sec
                    .unwrap_or(default_timeout_sec)
                    .min(budget_left)
                    .max(1),
            );
            let permit = Arc::clone(&sem).acquire_owned().await?;

            handles.push(tokio::task::spawn_blocking(move || {
                let _p = permit;
                let res = execute_command(&job.command, &job_cwd, job_timeout, true);
                (id, job.command, res)
            }));
        }

        for h in handles {
            let (id, command, res) = h.await?;
            let outcome = match res {
                Ok(out) => to_job_outcome(id.clone(), command, out),
                Err(e) => ExecJobOutcome {
                    id: id.clone(),
                    command,
                    exit_code: Some(-1),
                    timed_out: false,
                    skipped: false,
                    skip_reason: None,
                    orphan_pipes_closed: false,
                    duration_ms: 0,
                    combined_output: format!("spawn error: {}", e),
                },
            };
            if outcome.timed_out || outcome.exit_code != Some(0) {
                any_failed = true;
            }
            outcomes_map.insert(id, outcome);
        }

        remaining = next_remaining;
    }

    let ordered: Vec<ExecJobOutcome> = jobs
        .iter()
        .map(|(id, _, _)| outcomes_map.remove(id).expect("job outcome present"))
        .collect();

    let passed = ordered
        .iter()
        .filter(|o| !o.skipped && !o.timed_out && o.exit_code == Some(0))
        .count();
    let skipped = ordered.iter().filter(|o| o.skipped).count();
    let failed = ordered.len().saturating_sub(passed + skipped);
    let total_duration_ms = batch_start.elapsed().as_millis() as u64;

    // Build both full raw log (for spill) and formatted inline view
    let mut raw_sections = Vec::with_capacity(ordered.len());
    let mut compact_sections = Vec::with_capacity(ordered.len());
    let per_job_cap = (req
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .saturating_sub(400)
        / ordered.len().max(1))
    .max(512);

    for o in &ordered {
        let status_tag = if o.skipped {
            format!(
                "SKIPPED ({})",
                o.skip_reason.as_deref().unwrap_or("skipped")
            )
        } else if o.timed_out {
            format!("TIMEOUT ({}ms)", o.duration_ms)
        } else if o.exit_code == Some(0) {
            format!("OK ({}ms)", o.duration_ms)
        } else {
            format!(
                "FAIL exit={:?} ({}ms)",
                o.exit_code.unwrap_or(-1),
                o.duration_ms
            )
        };
        let pipe_note = if o.orphan_pipes_closed {
            " [orphan child pipes closed]"
        } else {
            ""
        };
        let header = format!("[{}] {} — `{}`{}", o.id, status_tag, o.command, pipe_note);

        raw_sections.push(if o.combined_output.is_empty() {
            header.clone()
        } else {
            format!("{}\n{}", header, o.combined_output)
        });

        let body = if o.skipped {
            String::new()
        } else if output_mode == BatchOutputMode::Compact
            && !o.timed_out
            && o.exit_code == Some(0)
        {
            let lines = o.combined_output.lines().count();
            if lines == 0 {
                String::new()
            } else {
                let first = o
                    .combined_output
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or("")
                    .trim();
                let preview: String = first.chars().take(120).collect();
                format!("  ({} lines; first: {})", lines, preview)
            }
        } else {
            let mut folded = fold_head_tail(&o.combined_output, per_job_cap, 55);
            if o.timed_out {
                folded.push_str(
                    "\n  [hint: if this is a watch/dev server, pass a one-shot flag or run via native shell]",
                );
            }
            folded
        };

        if body.is_empty() {
            compact_sections.push(header);
        } else {
            compact_sections.push(format!("{}\n{}", header, body));
        }
    }

    let summary_line = format!(
        "batch_exec: {}/{} ok, {} failed, {} skipped ({}ms)",
        passed,
        ordered.len(),
        failed,
        skipped,
        total_duration_ms
    );
    let raw_full = format!("{}\n\n{}", summary_line, raw_sections.join("\n\n"));
    let formatted = format!("{}\n\n{}", summary_line, compact_sections.join("\n\n"));

    let cap = req
        .max_output_bytes
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
        .clamp(500, 64_000);

    // If raw_full exceeded budget or formatted exceeded budget, preserve full untruncated raw_full in spill
    let outcome = if formatted.len() <= cap {
        let mut spill_path = None;
        let mut text = formatted;
        let mut truncated = false;
        if raw_full.len() > cap && failed > 0 {
            if let Ok(Some(p)) = crate::output::write_spill(spill_cfg, "batch_exec", &raw_full) {
                let note = format!("\n[Full output saved: {}]", p.display());
                if text.len() + note.len() <= cap {
                    text.push_str(&note);
                }
                spill_path = Some(p);
                truncated = true;
            }
        }
        crate::output::BudgetOutcome {
            final_bytes: text.len(),
            raw_bytes: raw_full.len(),
            text,
            truncated,
            spill_path,
        }
    } else {
        // Write full raw log to spill, then budget the formatted text
        let spill = crate::output::write_spill(spill_cfg, "batch_exec", &raw_full)
            .ok()
            .flatten();
        let mut no_double_spill = spill_cfg.clone();
        no_double_spill.enabled = false;
        let mut b = enforce_budget(&formatted, cap, "batch_exec", true, &no_double_spill);
        if let Some(p) = spill {
            let note = format!("\n[Full output saved: {}]", p.display());
            if b.text.len() + note.len() <= cap {
                b.text.push_str(&note);
                b.final_bytes = b.text.len();
            }
            b.spill_path = Some(p);
        }
        b.raw_bytes = raw_full.len();
        b
    };

    Ok(BatchExecResult {
        text: outcome.text,
        raw_bytes: outcome.raw_bytes,
        final_bytes: outcome.final_bytes,
        truncated: outcome.truncated,
        spill_path: outcome.spill_path,
        job_count: ordered.len(),
        passed,
        failed,
        skipped,
        total_duration_ms,
        outcomes: ordered,
    })
}

fn to_job_outcome(id: String, command: String, out: SpawnedOutput) -> ExecJobOutcome {
    let clean_out = strip_ansi(&out.stdout);
    let clean_err = strip_ansi(&out.stderr);
    let combined = match (clean_out.trim().is_empty(), clean_err.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => clean_out.trim_end().to_string(),
        (true, false) => clean_err.trim_end().to_string(),
        (false, false) => format!("{}\n--- stderr ---\n{}", clean_out.trim_end(), clean_err.trim_end()),
    };
    ExecJobOutcome {
        id,
        command,
        exit_code: out.exit_code,
        timed_out: out.timed_out,
        skipped: false,
        skip_reason: None,
        orphan_pipes_closed: out.orphan_pipes_closed,
        duration_ms: out.duration_ms,
        combined_output: combined,
    }
}

fn validate_acyclic(jobs: &[(String, ExecJob, PathBuf)]) -> Result<()> {
    let mut visited: HashMap<&str, u8> = HashMap::new(); // 0=unvisited, 1=visiting, 2=done
    let by_id: HashMap<&str, &ExecJob> = jobs.iter().map(|(id, j, _)| (id.as_str(), j)).collect();

    fn dfs<'a>(
        node: &'a str,
        by_id: &HashMap<&'a str, &'a ExecJob>,
        visited: &mut HashMap<&'a str, u8>,
    ) -> Result<()> {
        match visited.get(node).copied().unwrap_or(0) {
            1 => bail!("cyclic dependency detected involving job '{}'", node),
            2 => return Ok(()),
            _ => {}
        }
        visited.insert(node, 1);
        if let Some(job) = by_id.get(node) {
            for dep in &job.after {
                dfs(dep.as_str(), by_id, visited)?;
            }
        }
        visited.insert(node, 2);
        Ok(())
    }

    for (id, _, _) in jobs {
        dfs(id.as_str(), &by_id, &mut visited)?;
    }
    Ok(())
}

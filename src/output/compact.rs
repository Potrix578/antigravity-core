use crate::output::spill::{floor_char_boundary, write_spill, SpillConfig};
use regex::Regex;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Safe inline UTF-8 byte cap staying well beneath Antigravity's 10 KB spill threshold.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 8_800;

#[derive(Debug, Clone)]
pub struct BudgetOutcome {
    pub text: String,
    pub raw_bytes: usize,
    pub final_bytes: usize,
    pub truncated: bool,
    pub spill_path: Option<PathBuf>,
}

/// Remove ANSI CSI / OSC escape sequences while preserving readable text.
pub fn strip_ansi(input: &str) -> String {
    static ANSI_RE: OnceLock<Regex> = OnceLock::new();
    let re = ANSI_RE.get_or_init(|| {
        Regex::new(r"\x1B(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\)|[@-Z\\-_])")
            .expect("valid ansi regex")
    });
    re.replace_all(input, "").into_owned()
}

/// Fold a large text block preserving BOTH the leading root cause (head) and
/// trailing summary/stack (tail) strictly within `max_bytes` UTF-8 bytes.
pub fn fold_head_tail(input: &str, max_bytes: usize, head_ratio_pct: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    if max_bytes < 64 {
        let end = floor_char_boundary(input, max_bytes);
        return input[..end].to_string();
    }

    let marker_reserve = 96;
    let usable = max_bytes.saturating_sub(marker_reserve);
    let ratio = head_ratio_pct.clamp(20, 80);
    let head_budget = (usable * ratio) / 100;
    let tail_budget = usable.saturating_sub(head_budget);

    // Prefer snapping head to a newline boundary when reasonable
    let mut head_end = floor_char_boundary(input, head_budget);
    if let Some(nl) = input[..head_end].rfind('\n') {
        if nl > head_budget / 2 {
            head_end = nl + 1;
        }
    }

    // Prefer snapping tail to a newline boundary
    let mut tail_start = input.len().saturating_sub(tail_budget);
    while tail_start < input.len() && !input.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start < head_end {
        tail_start = head_end;
    } else if let Some(rel_nl) = input[tail_start..].find('\n') {
        let candidate = tail_start + rel_nl + 1;
        if candidate < input.len() && (input.len() - candidate) >= tail_budget / 2 {
            tail_start = candidate;
        }
    }

    let omitted_bytes = tail_start.saturating_sub(head_end);
    let omitted_lines = input[head_end..tail_start].bytes().filter(|&b| b == b'\n').count();
    let marker = format!(
        "\n... [folded {} lines / {} bytes] ...\n",
        omitted_lines, omitted_bytes
    );

    let mut out = String::with_capacity(max_bytes);
    out.push_str(&input[..head_end]);
    out.push_str(&marker);
    out.push_str(&input[tail_start..]);

    if out.len() > max_bytes {
        let cut = floor_char_boundary(&out, max_bytes);
        out.truncate(cut);
    }
    out
}

/// Enforce the hard inline UTF-8 byte budget, optionally folding head+tail and writing
/// full untruncated output to a local spill file so zero context is silently discarded.
pub fn enforce_budget(
    raw: &str,
    max_bytes: usize,
    label: &str,
    use_head_tail: bool,
    spill_cfg: &SpillConfig,
) -> BudgetOutcome {
    let raw_bytes = raw.len();
    if raw_bytes <= max_bytes || max_bytes == 0 {
        return BudgetOutcome {
            text: raw.to_string(),
            raw_bytes,
            final_bytes: raw_bytes,
            truncated: false,
            spill_path: None,
        };
    }

    let spill_path = write_spill(spill_cfg, label, raw).ok().flatten();
    let footer = match &spill_path {
        Some(p) => format!(
            "\n[truncated: {}B -> <= {}B | Full output saved: {}]",
            raw_bytes,
            max_bytes,
            p.display()
        ),
        None => format!("\n[truncated: {}B -> <= {}B]", raw_bytes, max_bytes),
    };

    let body_budget = max_bytes.saturating_sub(footer.len());
    let mut result = if body_budget < 32 {
        let end = floor_char_boundary(raw, max_bytes);
        raw[..end].to_string()
    } else if use_head_tail {
        let mut folded = fold_head_tail(raw, body_budget, 55);
        folded.push_str(&footer);
        folded
    } else {
        let mut cut = floor_char_boundary(raw, body_budget);
        if let Some(nl) = raw[..cut].rfind('\n') {
            if nl > body_budget / 2 {
                cut = nl;
            }
        }
        let mut s = String::with_capacity(cut + footer.len());
        s.push_str(&raw[..cut]);
        s.push_str(&footer);
        s
    };

    if result.len() > max_bytes {
        let end = floor_char_boundary(&result, max_bytes);
        result.truncate(end);
    }

    let final_bytes = result.len();
    BudgetOutcome {
        text: result,
        raw_bytes,
        final_bytes,
        truncated: true,
        spill_path,
    }
}

pub mod compact;
pub mod spill;

pub use compact::{
    enforce_budget, fold_head_tail, strip_ansi, BudgetOutcome, DEFAULT_MAX_OUTPUT_BYTES,
};
pub use spill::{write_spill, SpillConfig};

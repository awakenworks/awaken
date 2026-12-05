//! Hard execution budget circuit-breaker and atomic checkpoint persistence.

use std::path::Path;

use serde::Serialize;

use super::schema::EvalBudget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetExceeded {
    pub reason: String,
}

impl std::fmt::Display for BudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for BudgetExceeded {}

/// Enforces hard ceilings on model call count and total reported tokens so an
/// evaluation or optimization round cannot run away on retries or loops.
#[derive(Debug, Clone)]
pub struct BudgetTracker {
    limits: EvalBudget,
    model_calls: u64,
    total_tokens: u64,
}

impl BudgetTracker {
    pub fn new(limits: EvalBudget) -> Result<Self, String> {
        if limits.max_model_calls == 0
            || limits.max_total_tokens == 0
            || limits.request_timeout_ms == 0
        {
            return Err("evaluation budget limits must all be positive".into());
        }
        Ok(Self {
            limits,
            model_calls: 0,
            total_tokens: 0,
        })
    }

    /// Reserve one model call before dispatching a provider request.
    pub fn try_consume_call(&mut self) -> Result<(), BudgetExceeded> {
        if self.model_calls >= self.limits.max_model_calls {
            return Err(BudgetExceeded {
                reason: format!(
                    "model call budget exhausted ({}/{})",
                    self.model_calls, self.limits.max_model_calls
                ),
            });
        }
        if self.total_tokens >= self.limits.max_total_tokens {
            return Err(BudgetExceeded {
                reason: format!(
                    "token budget exhausted ({}/{})",
                    self.total_tokens, self.limits.max_total_tokens
                ),
            });
        }
        self.model_calls += 1;
        Ok(())
    }

    pub fn record_tokens(&mut self, input_tokens: u64, output_tokens: u64) {
        self.total_tokens = self
            .total_tokens
            .saturating_add(input_tokens)
            .saturating_add(output_tokens);
    }

    #[must_use]
    pub fn model_calls(&self) -> u64 {
        self.model_calls
    }

    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.total_tokens
    }

    #[must_use]
    pub fn limits(&self) -> EvalBudget {
        self.limits
    }
}

/// Atomically persist a JSON checkpoint via `<path>.tmp` -> `rename` so
/// interruption never leaves a truncated campaign file.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create directory {}: {error}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    let payload = serde_json::to_string_pretty(value)
        .map_err(|error| format!("failed to serialize checkpoint: {error}"))?;
    std::fs::write(&tmp, format!("{payload}\n"))
        .map_err(|error| format!("failed to write temp checkpoint {}: {error}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|error| {
        format!(
            "failed to rename checkpoint {} -> {}: {error}",
            tmp.display(),
            path.display()
        )
    })
}

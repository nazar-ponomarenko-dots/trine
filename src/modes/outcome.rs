use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunOutcome {
    Completed,
    VerifyFailed {
        command: String,
        exit_code: i32,
        attempts: usize,
    },
    Aborted {
        reason: String,
    },
}

impl RunOutcome {
    pub fn is_success(&self) -> bool {
        matches!(self, RunOutcome::Completed)
    }

    pub fn exit_code(&self) -> i32 {
        match self {
            RunOutcome::Completed => 0,
            RunOutcome::VerifyFailed { .. } => 2,
            RunOutcome::Aborted { .. } => 1,
        }
    }

    pub fn message(&self) -> Option<String> {
        match self {
            RunOutcome::Completed => None,
            RunOutcome::VerifyFailed {
                command,
                exit_code,
                attempts,
            } => Some(format!(
                "verify gate `{command}` failed (exit {exit_code}) after {attempts} repair attempt(s)"
            )),
            RunOutcome::Aborted { reason } => Some(reason.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_failure_maps_to_exit_code_two() {
        let outcome = RunOutcome::VerifyFailed {
            command: "cargo test".to_string(),
            exit_code: 101,
            attempts: 3,
        };
        assert_eq!(outcome.exit_code(), 2);
        assert!(!outcome.is_success());
        assert!(outcome.message().unwrap().contains("cargo test"));
        assert_eq!(RunOutcome::Completed.exit_code(), 0);
    }
}

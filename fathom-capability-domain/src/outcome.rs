#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionSuccess {
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionFailure {
    pub code: String,
    pub message: String,
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    InputError(ActionFailure),
    RuntimeError(ActionFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityActionResult {
    pub outcome: Result<ActionSuccess, ActionError>,
    pub execution_time_ms: u64,
}

impl CapabilityActionResult {
    pub fn success(output: impl Into<String>, execution_time_ms: u64) -> Self {
        Self {
            outcome: Ok(ActionSuccess {
                output: output.into(),
            }),
            execution_time_ms,
        }
    }

    pub fn input_error(
        code: impl Into<String>,
        message: impl Into<String>,
        output: Option<String>,
        execution_time_ms: u64,
    ) -> Self {
        Self {
            outcome: Err(ActionError::InputError(ActionFailure {
                code: code.into(),
                message: message.into(),
                output,
            })),
            execution_time_ms,
        }
    }

    pub fn runtime_error(
        code: impl Into<String>,
        message: impl Into<String>,
        output: Option<String>,
        execution_time_ms: u64,
    ) -> Self {
        Self {
            outcome: Err(ActionError::RuntimeError(ActionFailure {
                code: code.into(),
                message: message.into(),
                output,
            })),
            execution_time_ms,
        }
    }
}

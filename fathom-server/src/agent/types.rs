use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptItem {
    Message {
        role: String,
        label: String,
        content: String,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: String,
    },
}

impl PromptItem {
    pub fn byte_len(&self) -> usize {
        match self {
            Self::Message { content, .. } => content.len(),
            Self::FunctionCall {
                call_id,
                name,
                arguments,
            } => call_id.len() + name.len() + arguments.len() + 32,
            Self::FunctionCallOutput { call_id, output } => call_id.len() + output.len() + 24,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionInvocation {
    pub action_id: String,
    pub args_json: String,
    pub call_key: String,
    pub call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelUsageMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: u64,
    pub reasoning_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelInvocationOutcome {
    pub invocations: Vec<ActionInvocation>,
    pub assistant_outputs: Vec<String>,
    pub reasoning_summary: String,
    pub usage: Option<ModelUsageMetrics>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ModelError {
    pub message: String,
    pub retryable: bool,
    pub semantic: bool,
    pub context_overflow: bool,
}

impl ModelError {
    pub fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            semantic: false,
            context_overflow: false,
        }
    }

    pub fn non_retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            semantic: false,
            context_overflow: false,
        }
    }

    pub fn semantic(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            semantic: true,
            context_overflow: false,
        }
    }

    pub fn context_overflow(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
            semantic: false,
            context_overflow: true,
        }
    }
}

impl fmt::Display for ModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ModelError {}

pub(crate) const DEFAULT_EXECUTION_TIMEOUT_MS: u64 = 120_000;
pub(crate) const DEFAULT_MAX_STDOUT_BYTES: usize = 262_144;
pub(crate) const DEFAULT_MAX_STDERR_BYTES: usize = 262_144;
pub(crate) const MAX_ENV_VARS: usize = 128;
pub(crate) const MAX_COMMAND_BYTES: usize = 16_384;

pub(crate) fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }

    chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
}

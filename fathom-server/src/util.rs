use sha2::{Digest, Sha256};
use uuid::Uuid;

pub fn now_unix_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::now_v7().simple())
}

pub fn generate_plaintext_token() -> String {
    format!("fth_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub fn hash_token(plaintext: &str) -> String {
    let digest = Sha256::digest(plaintext.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub fn floor_char_boundary(s: &str, index: usize) -> usize {
    let mut idx = index.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

pub fn ceil_char_boundary(s: &str, index: usize) -> usize {
    let mut idx = index.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

pub fn truncate_utf8_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let end = floor_char_boundary(s, max_bytes);
    format!("{}... [{} bytes omitted]", &s[..end], s.len() - end)
}

pub fn truncate_utf8_head_tail(s: &str, head_bytes: usize, tail_bytes: usize) -> String {
    if s.len() <= head_bytes.saturating_add(tail_bytes) {
        return s.to_string();
    }
    let head_end = floor_char_boundary(s, head_bytes);
    let raw_tail_start = s.len().saturating_sub(tail_bytes);
    let tail_start = ceil_char_boundary(s, raw_tail_start).max(head_end);
    let omitted = tail_start.saturating_sub(head_end);
    if omitted == 0 {
        return s.to_string();
    }
    format!(
        "{}\n... [{} bytes omitted] ...\n{}",
        &s[..head_end],
        omitted,
        &s[tail_start..]
    )
}

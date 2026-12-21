//! Fields shared by runtime snapshots and saved pacing captures.

use std::str::FromStr;

pub(crate) const MAX_LINE: usize = 256 << 10;
pub(crate) const OPERATION: &str = "framegen-vulkan: present diagnostics: operation=";
pub(crate) const SKIP_KEYS: [&str; 5] = [
    "generated_skip_readiness",
    "generated_skip_expedite",
    "generated_skip_give_up",
    "generated_skip_acquire",
    "generated_skip_other",
];

/// The value of `key` among the space-separated `key=value` tokens of a record.
pub(crate) fn field<'a>(fields: &'a str, key: &str) -> Option<&'a str> {
    fields.split(' ').find_map(|token| {
        let (name, value) = token.split_once('=')?;
        (name == key).then_some(value)
    })
}

pub(crate) fn number<T: FromStr>(fields: &str, key: &str) -> Option<T> {
    field(fields, key)?.parse().ok()
}

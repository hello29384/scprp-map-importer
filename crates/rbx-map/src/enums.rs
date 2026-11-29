//! Roblox enum value -> name tables.
//!
//! These are the exact tables from the Python converter's `enums.json`, embedded
//! at compile time. `enum(group, value)` reproduces convert.py's `enum()`:
//! it fails loudly on an unknown value rather than guessing, so a Roblox update
//! that introduces a new material surfaces as a clear error instead of a wrong
//! map.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::OnceLock;

const ENUMS_JSON: &str = include_str!("enums.json");

type Table = HashMap<String, HashMap<String, String>>;

fn tables() -> &'static Table {
    static TABLES: OnceLock<Table> = OnceLock::new();
    TABLES.get_or_init(|| {
        serde_json::from_str(ENUMS_JSON).expect("embedded enums.json is valid JSON")
    })
}

/// Resolve an enum member name for `group` and integer `value`.
///
/// `value` is accepted as f64 because property values flow through a numeric
/// type; it must be integral (enum tokens always are).
pub fn enum_name(group: &str, value: f64) -> Result<String> {
    let key = format_int_key(value);
    tables()
        .get(group)
        .and_then(|g| g.get(&key))
        .cloned()
        .ok_or_else(|| {
            Error::format(format!(
                "Unknown {group} enum value {key}; update enums.json"
            ))
        })
}

/// Every member of `group`: value and name.
pub fn enum_members(group: &str) -> Vec<(f64, String)> {
    tables()
        .get(group)
        .map(|g| g.iter().filter_map(|(value, name)| Some((value.parse().ok()?, name.clone()))).collect())
        .unwrap_or_default()
}

/// The value of `group`'s member `name`, if it has one.
pub fn enum_value(group: &str, name: &str) -> Option<f64> {
    tables().get(group)?.iter().find(|(_, n)| n.as_str() == name).and_then(|(value, _)| value.parse().ok())
}

/// Format a numeric enum token the way Python's `str(int(value))` would, so the
/// lookup key matches the JSON exactly (e.g. 1088.0 -> "1088").
fn format_int_key(value: f64) -> String {
    // Enum tokens are small non-negative integers. Round defensively; a
    // non-integral value simply won't match any key and yields a clean error.
    if value.is_finite() && value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// The colour (0-1 RGB) of a legacy `BrickColor` number, for parts saved
/// before `Color` existed.
pub fn brick_color(number: f64) -> Option<[f64; 3]> {
    let c = rbx_types::BrickColor::from_number(u16::try_from(number as i64).ok()?)?.to_color3uint8();
    Some([c.r as f64 / 255.0, c.g as f64 / 255.0, c.b as f64 / 255.0])
}

#[cfg(test)]
mod tests {
    #[test]
    fn brick_colors() {
        // 1001 Institutional white, 199 Dark stone grey.
        assert_eq!(super::brick_color(1001.0), Some([248.0 / 255.0; 3]));
        assert_eq!(super::brick_color(199.0), Some([99.0 / 255.0, 95.0 / 255.0, 98.0 / 255.0]));
        assert_eq!(super::brick_color(-1.0), None);
    }
}

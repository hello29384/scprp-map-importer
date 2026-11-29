//! `CONVERTER_VERSION`: a hash of the code that turns an uploaded file into
//! a stored map (`rbx-map`'s source and the bot's). A stored map made by
//! other code is converted again when its file is uploaded again (see
//! `storage::AppState::add_map`), so a fix reaches maps already uploaded;
//! uploads are cached by content, so only what changed goes to Roblox again.
//!
//! `SCPRP_BUILD_SHA` is the optional compile-time provenance stamp. The release
//! workflow passes the tag's commit; a local `cargo build` leaves it unset and
//! gets `local`. Only a full 40-hex git id is accepted, so no other environment
//! value (especially a secret) can reach the binary through this channel.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Exact 40-hex git object id, case-insensitive. Nothing else is a valid
/// provenance stamp; in particular a partial id or an arbitrary string that
/// happened to be set in the environment must never be embedded or printed.
fn is_full_sha(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn main() {
    let dirs = ["../rbx-map/src", "src"];
    let mut paths = Vec::new();
    for dir in dirs {
        println!("cargo:rerun-if-changed={dir}");
        files(Path::new(dir), &mut paths);
    }
    paths.sort();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for path in &paths {
        path.to_string_lossy().replace('\\', "/").hash(&mut hasher);
        std::fs::read(path).unwrap_or_default().hash(&mut hasher);
    }
    println!("cargo:rustc-env=CONVERTER_VERSION={:016x}", hasher.finish());

    // A changed stamp must recompile the crate: `option_env!`/`env!` values are
    // baked at compile time, so the cached binary would otherwise keep the old
    // identity even when the release workflow stamps a different commit.
    println!("cargo:rerun-if-env-changed=SCPRP_BUILD_SHA");
    let sha = match std::env::var("SCPRP_BUILD_SHA") {
        Ok(value) if is_full_sha(&value) => value.to_ascii_lowercase(),
        _ => "local".to_string(),
    };
    // Only the sanitised value is emitted; the raw environment is never echoed
    // into cargo output or the compiled binary.
    println!("cargo:rustc-env=SCPRP_BUILD_SHA={sha}");
}

#[cfg(test)]
mod tests {
    use super::is_full_sha;

    #[test]
    fn only_full_git_ids_are_accepted() {
        let sha = "da79b6614d2f17c8896b18681e0af5718c79163e";
        assert!(is_full_sha(sha));
        assert!(is_full_sha(&sha.to_ascii_uppercase()));
        let bad = vec![
            String::new(),
            "local".into(),
            "da79b66".into(),
            sha[..39].to_string(),
            format!("{sha}0"),
            "not-a-sha-secret-token".into(),
            format!("{sha}\n"),
            "da79b6614d2f17c8896b18681e0af5718c7916é".into(),
        ];
        for value in &bad {
            assert!(!is_full_sha(value), "accepted invalid stamp: {value:?}");
        }
    }
}

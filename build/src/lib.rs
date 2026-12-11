// SPDX-License-Identifier: MIT OR Apache-2.0
//! The build mark `esp32_platform::app_desc!` puts in an image's descriptor.
//!
//! Call [`emit_identity_env`] once from the application's `build.rs`:
//!
//! ```no_run
//! fn main() {
//!     esp32_platform_build::emit_identity_env("s3", 8);
//! }
//! ```
//!
//! The mark is `<features>/<commit><dirty>`: a tag the caller chooses, the
//! commit of the repository holding the calling crate, abbreviated to exactly
//! `hash_len` hex digits, and `+` for a tree with uncommitted or untracked
//! changes. The binary's name is joined to it by `app_desc!`, the one place
//! that knows which binary of a package is being built, and that place also
//! refuses a mark over the descriptor's 31 bytes.
#![allow(clippy::needless_doctest_main, reason = "the example is a build script; its main is the subject")]

use vergen_gitcl::{Emitter, Gitcl};

/// What `esp32_platform::app_desc!` reads.
pub const BUILD_MARK_ENV: &str = "ESP32_PLATFORM_BUILD_MARK";

/// The narrowest abbreviation produced: the floor `git rev-parse --short` keeps.
const MIN_HASH_LEN: usize = 4;

/// A full sha1.
const SHA_LEN: usize = 40;

/// Sets [`BUILD_MARK_ENV`] for the calling crate to `<features>/<commit><dirty>`,
/// or `<commit><dirty>` when `features` is empty.
///
/// The commit is `unknown` where no git state can be read (no `git`, or a
/// source tarball): the build goes on and the mark says so.
pub fn emit_identity_env(features: &str, hash_len: usize) {
    let commit = git_mark(hash_len).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env={BUILD_MARK_ENV}={}", join_mark(features, &commit));
}

fn join_mark(features: &str, commit: &str) -> String {
    if features.is_empty() { commit.to_string() } else { format!("{features}/{commit}") }
}

/// The commit half of the mark, from the state `vergen` reads and leaves set.
fn git_mark(hash_len: usize) -> Option<String> {
    // The full sha, abbreviated by `abbreviate`; untracked files count as dirty.
    let gitcl = Gitcl::builder().sha(false).dirty(true).build();
    Emitter::default().add_instructions(&gitcl).ok()?.emit_and_set().ok()?;
    let sha = std::env::var("VERGEN_GIT_SHA").ok()?;
    let dirty = std::env::var("VERGEN_GIT_DIRTY").is_ok_and(|d| d == "true");
    abbreviate(&sha, hash_len, dirty)
}

/// `<hash><dirty>`, exactly `hash_len` digits wide, where `git --short` would
/// widen an ambiguous prefix and break a mark that fit at a width already tested.
///
/// `None` for anything not a hash, such as `vergen`'s idempotent placeholder.
fn abbreviate(sha: &str, hash_len: usize, dirty: bool) -> Option<String> {
    if sha.is_empty() || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let short: String = sha.chars().take(hash_len.clamp(MIN_HASH_LEN, SHA_LEN)).collect();
    Some(if dirty { format!("{short}+") } else { short })
}

#[cfg(test)]
mod tests {
    use super::{MIN_HASH_LEN, SHA_LEN, abbreviate, join_mark};

    const SHA: &str = "0f63a49263039a4b1c2d3e4f5a6b7c8d9e0f1a2b";

    #[test]
    fn no_features_is_just_the_commit() {
        assert_eq!(join_mark("", "0f63a4+"), "0f63a4+");
    }

    #[test]
    fn features_prefix_the_commit() {
        assert_eq!(join_mark("c2", "9763b272+"), "c2/9763b272+");
    }

    #[test]
    fn the_width_asked_for_is_the_width_produced() {
        for hash_len in [4, 6, 8, 12, 16, 40] {
            let mark = abbreviate(SHA, hash_len, false).expect("a hex sha abbreviates");
            assert_eq!(mark.len(), hash_len, "hash_len={hash_len} produced {mark:?}");
            assert!(SHA.starts_with(&mark), "must be a prefix of the real hash: {mark:?}");
        }
    }

    #[test]
    fn a_width_below_the_floor_is_raised_to_it() {
        for hash_len in [0, 1, 3] {
            assert_eq!(abbreviate(SHA, hash_len, false).expect("abbreviates").len(), MIN_HASH_LEN);
        }
    }

    #[test]
    fn a_width_beyond_the_hash_is_bounded_by_it() {
        assert_eq!(abbreviate(SHA, 1000, false).expect("abbreviates"), SHA);
        assert_eq!(SHA.len(), SHA_LEN);
    }

    #[test]
    fn a_dirty_tree_adds_a_plus_beyond_the_width() {
        assert_eq!(abbreviate(SHA, 6, true).expect("abbreviates"), "0f63a4+");
    }

    #[test]
    fn a_placeholder_or_junk_is_no_commit() {
        assert_eq!(abbreviate("VERGEN_IDEMPOTENT_OUTPUT", 6, false), None);
        assert_eq!(abbreviate("", 6, false), None);
        assert_eq!(abbreviate("not-a-hash", 6, false), None);
    }
}

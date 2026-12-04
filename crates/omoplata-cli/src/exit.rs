//! Process exit codes shared by every `omo` command (#35, ADR-0011).
//!
//! Scripts branch on these, so each outcome has exactly one code:
//!
//! | code | meaning |
//! |------|---------|
//! | 0 | success; nothing unresolved |
//! | 1 | a fresh conflict: the merge/admission/rebase did not produce a clean result |
//! | 2 | the command failed: a usage error (clap) or a runtime error |
//! | 3 | success, but conflict values are carried (landable, resolve later) |
//!
//! Code 2 is reserved for failures because clap already uses it for usage
//! errors; "values present" used to share it, which made a bad invocation
//! indistinguishable from a successful scan that found values.

/// Success with nothing unresolved.
pub const OK: i32 = 0;
/// The command ran and found or produced carried conflict values (§5.4).
pub const CARRIED: i32 = 3;
/// A usage or runtime error (matches clap's usage-error code).
pub const ERROR: i32 = 2;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_error_matches_clap() {
        let codes = [OK, 1, ERROR, CARRIED];
        for (i, a) in codes.iter().enumerate() {
            for b in &codes[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // clap exits 2 on a usage error; ERROR must agree so "failed" is one code.
        assert_eq!(ERROR, 2);
    }
}

//! Locale of the web view on Linux.
//!
//! With `C.UTF-8` (minimal installs, containers) `WebKitGTK` reports the
//! language "C", which is no language tag: every date and number the interface
//! formats then fails with a `RangeError`. English takes its place.

use std::env;

const VARIABLES: [&str; 4] = ["LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LANG"];
const REPLACEMENT: &str = "en_US.UTF-8";

/// Replaces `C.<charset>` in the locale variables. Must run before any thread
/// starts and before GTK reads the locale.
pub fn avoid_c_locale() {
    for name in VARIABLES {
        if env::var(name).is_ok_and(|value| is_c_with_charset(&value)) {
            env::set_var(name, REPLACEMENT);
        }
    }
}

/// `C.UTF-8`, `C.utf8`, … Plain `C` and `POSIX` are fine: the web view knows them.
fn is_c_with_charset(value: &str) -> bool {
    value.starts_with("C.")
}

#[cfg(test)]
mod tests {
    use super::is_c_with_charset;

    #[test]
    fn only_c_with_a_charset_is_replaced() {
        assert!(is_c_with_charset("C.UTF-8"));
        assert!(is_c_with_charset("C.utf8"));
        for fine in [
            "",
            "C",
            "POSIX",
            "de_DE.UTF-8",
            "en_US.UTF-8",
            "ca_ES.UTF-8",
        ] {
            assert!(!is_c_with_charset(fine), "{fine}");
        }
    }
}

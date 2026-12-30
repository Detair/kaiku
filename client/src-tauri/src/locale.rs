//! Locale of the web view on Linux.
//!
//! With `C.UTF-8` (minimal installs, containers) `WebKitGTK` reports the
//! language "C", which is no language tag: every date and number the interface
//! formats then fails with a `RangeError`. English takes its place: `en_US.UTF-8`
//! where it is installed, else plain `C`, which the web view reads as English.

use std::env;
use std::process::Command;

const VARIABLES: [&str; 4] = ["LC_ALL", "LC_CTYPE", "LC_MESSAGES", "LANG"];

/// Replaces `C.<charset>` in the locale variables. Must run before any thread
/// starts and before GTK reads the locale.
pub fn avoid_c_locale() {
    let affected: Vec<_> = VARIABLES
        .into_iter()
        .filter(|name| env::var(name).is_ok_and(|value| is_c_with_charset(&value)))
        .collect();
    if affected.is_empty() {
        return;
    }
    let installed = Command::new("locale")
        .arg("-a")
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    let replacement = replacement(&installed);
    if replacement == "C" {
        // GLib would otherwise read file names as ASCII.
        env::set_var("G_FILENAME_ENCODING", "UTF-8");
    }
    for name in affected {
        env::set_var(name, replacement);
    }
}

/// The locale to use, given the output of `locale -a`.
fn replacement(installed: &str) -> &'static str {
    let english = |line: &str| {
        line.eq_ignore_ascii_case("en_US.utf8") || line.eq_ignore_ascii_case("en_US.UTF-8")
    };
    if installed.lines().any(|line| english(line.trim())) {
        "en_US.UTF-8"
    } else {
        "C"
    }
}

/// `C.UTF-8`, `C.utf8`, … Plain `C` and `POSIX` are fine: the web view knows them.
fn is_c_with_charset(value: &str) -> bool {
    value.starts_with("C.")
}

#[cfg(test)]
mod tests {
    use super::{is_c_with_charset, replacement};

    #[test]
    fn english_is_used_only_where_it_is_installed() {
        assert_eq!(replacement("C\nC.utf8\nen_US.utf8\nPOSIX\n"), "en_US.UTF-8");
        assert_eq!(replacement("C\nC.utf8\nde_DE.utf8\nPOSIX\n"), "C");
        assert_eq!(replacement(""), "C");
    }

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

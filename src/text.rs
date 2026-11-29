//! Small text and path helpers shared by the replay logic and the CLI.

use std::path::{Path, PathBuf};

/// Split on the separator, keeping empty fields, like Python str.split(char).
pub fn split(text: &str, sep: char) -> Vec<String> {
    text.split(sep).map(str::to_string).collect()
}

/// Lowercase without leaving ASCII, which is what Python str.lower does for the
/// filter values this program sees. Non-ASCII text is passed through unchanged.
pub fn ascii_lower(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else {
                ch
            }
        })
        .collect()
}

/// Substring test.
pub fn contains(haystack: &str, needle: &str) -> bool {
    haystack.contains(needle)
}

/// Replace the characters Windows forbids in file names.
pub fn sanitize_file_name(name: &str) -> String {
    const INVALID: [char; 9] = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    name.chars()
        .map(|ch| if INVALID.contains(&ch) { '_' } else { ch })
        .collect()
}

/// Build a path from UTF-8 text. pathlib.Path("") is the current directory, so an
/// empty string maps to a single dot rather than to an empty path.
pub fn path_from_utf8(text: &str) -> PathBuf {
    if text.is_empty() {
        return PathBuf::from(".");
    }
    PathBuf::from(text)
}

/// Render a path the way Python prints a pathlib.Path: native separators, so
/// forward slashes become backslashes on Windows.
pub fn path_to_utf8(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text.into_owned()
    }
}

/// Python len(): the number of characters, used for argparse's column maths.
pub fn display_width(text: &str) -> usize {
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_keeps_empty_fields() {
        assert_eq!(split("a_b__c", '_'), vec!["a", "b", "", "c"]);
        assert_eq!(split("", '_'), vec![""]);
    }

    #[test]
    fn sanitize_replaces_forbidden_characters() {
        assert_eq!(
            sanitize_file_name("a<b>c:d\"e/f\\g|h?i*j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
    }

    #[test]
    fn display_width_counts_characters() {
        assert_eq!(display_width("red-cat"), 7);
        assert_eq!(display_width("\u{4e2d}\u{6587}"), 2);
    }
}

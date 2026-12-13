//! Compiling regular expressions written by clients.

use regex::{Regex, RegexBuilder};

use crate::IndexError;

/// Longest accepted regular expression, in bytes.
pub const MAX_PATTERN_BYTES: usize = 4096;
/// Most memory a compiled regular expression may take, in bytes.
///
/// Matching time grows with the compiled size, so this bounds both. It is enough for long lists of
/// alternatives, and for a few classes such as `\w` that cover all of Unicode.
pub const MAX_COMPILED_PATTERN_BYTES: usize = 256 * 1024;
/// Most regular expressions in one selector, which bounds their combined size.
pub const MAX_PATTERNS: usize = 16;
const MAX_CACHE_BYTES: usize = 1024 * 1024;

/// Compiles a regular expression that has to match the whole value of `label`.
pub fn compile(label: &str, pattern: &str) -> Result<Regex, IndexError> {
    let invalid = |reason| IndexError::InvalidRegex {
        label: label.to_owned(),
        reason,
    };
    if pattern.len() > MAX_PATTERN_BYTES {
        let reason = format!("the expression is longer than {MAX_PATTERN_BYTES} bytes");
        return Err(invalid(reason));
    }
    // Checking the expression by itself first keeps one like `a)|(b` from closing the group.
    build(pattern)
        .and_then(|_| build(&format!(r"\A(?:{pattern})\z")))
        .map_err(|error| invalid(summarize(&error)))
}

/// The error for a selector with more than [`MAX_PATTERNS`], naming the label of the first in excess.
pub fn too_many(label: &str) -> IndexError {
    IndexError::InvalidRegex {
        label: label.to_owned(),
        reason: format!("a selector can have at most {MAX_PATTERNS} regular expressions"),
    }
}

fn build(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .size_limit(MAX_COMPILED_PATTERN_BYTES)
        .dfa_size_limit(MAX_CACHE_BYTES)
        .build()
}

/// Reduces a message that draws the expression over several lines to its last line, which says
/// what is wrong. Errors are sent to clients as a single line.
fn summarize(error: &regex::Error) -> String {
    let message = error.to_string();
    let last = message.lines().last().unwrap_or_default();
    last.trim_start_matches("error: ").to_owned()
}

#[cfg(test)]
mod tests {
    use super::{MAX_PATTERN_BYTES, compile};

    #[test]
    fn expressions_match_whole_values() {
        for (pattern, matching, other) in [
            ("web", "web", "web-1"),
            ("a|ab", "ab", "abc"),
            ("a|b", "b", "xb"),
            ("", "", "a"),
            ("(?i)WEB", "web", "webs"),
            ("(?m)^a$", "a", "a\nb"),
            (".*-1", "web-1", "web-10"),
        ] {
            let regex = compile("host", pattern).unwrap();
            assert!(regex.is_match(matching), "{pattern} on {matching}");
            assert!(!regex.is_match(other), "{pattern} on {other}");
        }
    }

    #[test]
    fn malformed_and_oversized_expressions_are_refused() {
        let too_long = "a".repeat(MAX_PATTERN_BYTES + 1);
        for pattern in [
            "(",
            "a)|(b",
            "[z-a]",
            "(\n",
            "\\",
            "(a{1000}){1000}",
            too_long.as_str(),
        ] {
            let error = compile("host", pattern).unwrap_err();
            assert_eq!(error.code(), "INVALID_REGEX");
            let message = error.to_string();
            assert_eq!(message.lines().count(), 1, "{message}");
        }
        let message = compile("host", "(a").unwrap_err().to_string();
        assert_eq!(
            message,
            "invalid regular expression for label \"host\": unclosed group"
        );
    }

    #[test]
    fn longest_list_of_alternatives_is_accepted() {
        let hosts: Vec<_> = (0..500).map(|host| format!("w{host:03}")).collect();
        let regex = compile("host", &hosts.join("|")).unwrap();
        assert!(regex.is_match("w499"));
        assert!(!regex.is_match("w500"));
    }
}

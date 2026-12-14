//! Regular expressions as Prometheus understands them.
//!
//! Prometheus uses the library of Go, and Nova one for Rust. They look the same, but some expressions mean
//! something else without any error: `\s` and `\w` include letters of all scripts in one and not in the
//! other, `\<` is a character or the start of a word, and `[a&&b]` is a set of three characters or the part
//! that two sets share. So an expression is read here by the rules of Go, and written again in a way that
//! has only one meaning. What isn't known here is refused.

use std::{borrow::Cow, fmt::Write as _};

use regex::{Regex, RegexBuilder};

use crate::{Kind, Known, Problem, error::quote, names};

/// Longest regular expression that has to be compiled, in bytes.
///
/// A list of plain values, such as `a|b|c`, can be longer, because it isn't compiled.
pub const MAX_PATTERN_BYTES: usize = 4096;
/// Most memory that a compiled regular expression may take, in bytes.
pub const MAX_COMPILED_PATTERN_BYTES: usize = 256 * 1024;
/// Most regular expressions in a query that have to be compiled, which bounds their combined size.
pub const MAX_PATTERNS: usize = 100;
const MAX_CACHE_BYTES: usize = 1024 * 1024;
/// Go repeats a part of an expression at most this often.
const MAX_REPETITIONS: u32 = 1000;
const POSIX_CLASSES: &[&str] = &[
    "alnum", "alpha", "ascii", "blank", "cntrl", "digit", "graph", "lower", "print", "punct",
    "space", "upper", "word", "xdigit",
];

/// A regular expression that has to match a whole value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pattern {
    written: String,
    meaning: Meaning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Meaning {
    /// Only these values match. They are sorted, and none is there twice.
    Values(Vec<Box<str>>),
    /// An expression for the library that Nova uses.
    Expression(String),
}

/// A [`Pattern`] that is ready to be compared with values.
#[derive(Debug)]
pub struct CompiledPattern<'a>(Compiled<'a>);

#[derive(Debug)]
enum Compiled<'a> {
    Values(&'a [Box<str>]),
    Expression(Regex),
}

impl Pattern {
    /// Reads and checks an expression.
    pub(crate) fn new(written: &str) -> Result<Self, Problem> {
        let meaning = if let Some(values) = plain_values(written) {
            Meaning::Values(values)
        } else {
            if written.len() > MAX_PATTERN_BYTES {
                return Err(Problem::TooLarge(format!(
                    "the pattern {} is longer than {MAX_PATTERN_BYTES} bytes",
                    quote(written)
                )));
            }
            let expression = Translator::new(written).translate()?;
            compile(&expression).map_err(|error| refuse(written, &error))?;
            Meaning::Expression(expression)
        };
        Ok(Self {
            written: written.to_owned(),
            meaning,
        })
    }

    /// The expression as it was written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.written
    }

    /// The only values that match, sorted, if the expression is a list such as `a|b|c`.
    ///
    /// They can be looked up in an index. `None` means that values have to be compared one by one.
    #[must_use]
    pub fn values(&self) -> Option<&[Box<str>]> {
        match &self.meaning {
            Meaning::Values(values) => Some(values),
            Meaning::Expression(_) => None,
        }
    }

    /// Prepares the expression for comparing it with many values.
    ///
    /// A query keeps only the text of its expressions, so that it stays small until it runs.
    ///
    /// # Panics
    ///
    /// Never, because the expression was compiled once when the query was read.
    #[must_use]
    pub fn compile(&self) -> CompiledPattern<'_> {
        CompiledPattern(match &self.meaning {
            Meaning::Values(values) => Compiled::Values(values),
            Meaning::Expression(expression) => Compiled::Expression(
                compile(expression).expect("the expression was compiled before"),
            ),
        })
    }
}

impl CompiledPattern<'_> {
    /// Whether the whole value matches.
    #[must_use]
    pub fn matches(&self, value: &str) -> bool {
        match &self.0 {
            Compiled::Values(values) => values
                .binary_search_by(|known| known.as_ref().cmp(value))
                .is_ok(),
            Compiled::Expression(regex) => regex.is_match(value),
        }
    }
}

fn compile(expression: &str) -> Result<Regex, String> {
    RegexBuilder::new(expression)
        .size_limit(MAX_COMPILED_PATTERN_BYTES)
        .dfa_size_limit(MAX_CACHE_BYTES)
        .build()
        .map_err(|error| {
            if let regex::Error::CompiledTooBig(_) = error {
                return "it needs too much memory".to_owned();
            }
            // The last line says what is wrong. Those before it draw the expression.
            let message = error.to_string();
            let last = message.lines().last().unwrap_or_default();
            last.trim_start_matches("error: ").to_owned()
        })
}

fn refuse(written: &str, reason: &str) -> Problem {
    Problem::Invalid(format!(
        "the pattern {} isn't valid: {reason}",
        quote(written)
    ))
}

/// Splits a list such as `a|b|c` or `(a|b|c)`, as Grafana writes it for a choice of several values.
///
/// Returns `None` if anything in it has a special meaning.
fn plain_values(written: &str) -> Option<Vec<Box<str>>> {
    let list = written
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or(written);
    let mut values = Vec::new();
    let mut value = String::new();
    let mut characters = list.chars();
    while let Some(character) = characters.next() {
        match character {
            '|' => values.push(std::mem::take(&mut value).into_boxed_str()),
            '\\' => value.push(characters.next().filter(char::is_ascii_punctuation)?),
            '.' | '+' | '*' | '?' | '(' | ')' | '[' | '{' | '^' | '$' => return None,
            _ => value.push(character),
        }
    }
    values.push(value.into_boxed_str());
    values.sort_unstable();
    values.dedup();
    Some(values)
}

/// What can stand in a class such as `[a-z\d]`.
enum Member {
    Character(char),
    /// Already written for the other library.
    Class(&'static str),
}

struct Translator<'a> {
    written: &'a str,
    rest: &'a str,
    translated: String,
}

impl<'a> Translator<'a> {
    fn new(written: &'a str) -> Self {
        Self {
            written,
            rest: written,
            // Prometheus compares the whole value, and lets `.` match the end of a line.
            translated: r"\A(?s:".to_owned(),
        }
    }

    fn translate(mut self) -> Result<String, Problem> {
        let mut open_groups = 0_usize;
        // Whether there is something before that `*` can repeat, and whether that already happens.
        let mut repeatable = false;
        let mut repeated = false;
        while let Some(character) = self.next() {
            let mut now_repeated = false;
            match character {
                '*' | '+' | '?' | '{' => {
                    let repetition = if character == '{' {
                        self.repetition()?
                    } else {
                        Some(character.to_string().into())
                    };
                    if let Some(repetition) = repetition {
                        if !repeatable {
                            return Err(self.invalid("there is nothing to repeat"));
                        }
                        if repeated {
                            return Err(self.invalid("something is repeated twice"));
                        }
                        self.translated.push_str(&repetition);
                        // `a*?` finds the shortest match, which is the same when all has to match.
                        if self.take("?") {
                            self.translated.push('?');
                        }
                        now_repeated = true;
                    } else {
                        self.literal('{');
                    }
                    repeatable = true;
                }
                '(' => {
                    let is_group = self.group()?;
                    open_groups += usize::from(is_group);
                    repeatable = false;
                }
                ')' => {
                    open_groups = open_groups
                        .checked_sub(1)
                        .ok_or_else(|| self.invalid("a ( is missing"))?;
                    self.translated.push(')');
                    repeatable = true;
                }
                '|' => {
                    self.translated.push('|');
                    repeatable = false;
                }
                '^' | '$' | '.' => {
                    self.translated.push(character);
                    repeatable = true;
                }
                '[' => {
                    self.class()?;
                    repeatable = true;
                }
                '\\' => {
                    self.escape()?;
                    repeatable = true;
                }
                _ => {
                    self.literal(character);
                    repeatable = true;
                }
            }
            repeated = now_repeated;
        }
        if open_groups > 0 {
            return Err(self.invalid("a ) is missing"));
        }
        self.translated.push_str(r")\z");
        Ok(self.translated)
    }

    fn next(&mut self) -> Option<char> {
        let mut characters = self.rest.chars();
        let next = characters.next();
        self.rest = characters.as_str();
        next
    }

    fn take(&mut self, expected: &str) -> bool {
        let rest = self.rest.strip_prefix(expected);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn invalid(&self, reason: &str) -> Problem {
        refuse(self.written, reason)
    }

    /// Adds a character that stands for itself.
    fn literal(&mut self, character: char) {
        if character.is_alphanumeric() {
            self.translated.push(character);
        } else {
            write!(self.translated, r"\x{{{:x}}}", u32::from(character))
                .expect("writing to a string can't fail");
        }
    }

    /// Reads what follows a `{`. Unless it counts something, the `{` is an ordinary character.
    fn repetition(&mut self) -> Result<Option<Cow<'static, str>>, Problem> {
        let Some((counts, rest)) = self.rest.split_once('}') else {
            return Ok(None);
        };
        let (least, most) = counts
            .split_once(',')
            .map_or((counts, None), |(a, b)| (a, Some(b)));
        let is_count = |text: &str| {
            !text.is_empty()
                && text.bytes().all(|byte| byte.is_ascii_digit())
                && (text == "0" || !text.starts_with('0'))
        };
        if !is_count(least) || !most.is_none_or(|most| most.is_empty() || is_count(most)) {
            return Ok(None);
        }
        let read = |text: &str| text.parse().unwrap_or(u32::MAX);
        let most_count = most
            .filter(|most| !most.is_empty())
            .map_or(read(least), read);
        if read(least) > most_count || most_count > MAX_REPETITIONS {
            return Err(self.invalid("the number of repetitions isn't valid"));
        }
        self.rest = rest;
        Ok(Some(format!("{{{counts}}}").into()))
    }

    /// Reads what follows a `(`. Returns `false` if it only sets flags, as `(?i)` does.
    fn group(&mut self) -> Result<bool, Problem> {
        if !self.take("?") {
            self.translated.push_str("(?:");
            return Ok(true);
        }
        if self.take("P<") || self.take("<") {
            let name = self.rest.split_once('>').map(|(name, rest)| {
                self.rest = rest;
                name
            });
            let is_valid = |name: &str| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            };
            if !name.is_some_and(is_valid) {
                return Err(self.invalid("the name of a group isn't valid"));
            }
            self.translated.push_str("(?:");
            return Ok(true);
        }
        let end = self.rest.find([':', ')']).unwrap_or(0);
        let flags = &self.rest[..end];
        let (on, off) = flags
            .split_once('-')
            .map_or((flags, None), |(a, b)| (a, Some(b)));
        let known = |flags: &str| !flags.is_empty() && flags.chars().all(|c| "imsU".contains(c));
        let has_colon = self.rest[end..].starts_with(':');
        if !(known(on) || (on.is_empty() && (off.is_some() || has_colon))) || !off.is_none_or(known)
        {
            return Err(self.invalid("this kind of group isn't known"));
        }
        self.rest = &self.rest[end + 1..];
        self.translated.push_str("(?");
        self.translated.push_str(flags);
        self.translated.push(if has_colon { ':' } else { ')' });
        Ok(has_colon)
    }

    /// Reads what follows a `\` outside of a class.
    fn escape(&mut self) -> Result<(), Problem> {
        let translated = match self.rest.chars().next() {
            Some('A') => r"\A",
            Some('z') => r"\z",
            Some('b') => r"(?-u:\b)",
            Some('B') => r"(?-u:\B)",
            Some('Q' | 'E') => return Err(unsupported(r"patterns with \Q")),
            _ => {
                match self.member_escape()? {
                    Member::Character(character) => self.literal(character),
                    Member::Class(class) => write!(self.translated, "[{class}]")
                        .expect("writing to a string can't fail"),
                }
                return Ok(());
            }
        };
        self.next();
        self.translated.push_str(translated);
        Ok(())
    }

    /// Reads what follows a `\` and can also stand in a class.
    fn member_escape(&mut self) -> Result<Member, Problem> {
        let invalid = "an escape isn't known";
        let character = match self
            .next()
            .ok_or_else(|| self.invalid("it ends with a \\"))?
        {
            'd' => return Ok(Member::Class("0-9")),
            'D' => return Ok(Member::Class("^0-9")),
            'w' => return Ok(Member::Class("0-9A-Za-z_")),
            'W' => return Ok(Member::Class("^0-9A-Za-z_")),
            // Go leaves out the vertical tab.
            's' => return Ok(Member::Class(r"\t\n\x{c}\r\x{20}")),
            'S' => return Ok(Member::Class(r"^\t\n\x{c}\r\x{20}")),
            'p' | 'P' => return Err(unsupported(r"patterns with \p")),
            'a' => '\u{7}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            'x' => {
                let digits = if self.take("{") {
                    let (digits, rest) = self
                        .rest
                        .split_once('}')
                        .ok_or_else(|| self.invalid(invalid))?;
                    self.rest = rest;
                    digits
                } else {
                    let (digits, rest) = self
                        .rest
                        .split_at_checked(2)
                        .ok_or_else(|| self.invalid(invalid))?;
                    self.rest = rest;
                    digits
                };
                let is_hex = digits.bytes().all(|byte| byte.is_ascii_hexdigit());
                let code = u32::from_str_radix(digits, 16).ok().filter(|_| is_hex);
                code.and_then(char::from_u32)
                    .ok_or_else(|| self.invalid(invalid))?
            }
            character if character.is_ascii_punctuation() => character,
            _ => return Err(self.invalid(invalid)),
        };
        Ok(Member::Character(character))
    }

    /// Reads what follows a `[`.
    fn class(&mut self) -> Result<(), Problem> {
        let missing = "a ] is missing";
        self.translated.push('[');
        if self.take("^") {
            self.translated.push('^');
        }
        let mut first = true;
        // A `]` at the start is an ordinary character.
        while first || !self.rest.starts_with(']') {
            first = false;
            if self.rest.starts_with("[:")
                && let Some((name, rest)) = self.rest[2..].split_once(":]")
            {
                if !POSIX_CLASSES.contains(&name.strip_prefix('^').unwrap_or(name)) {
                    return Err(self.invalid("a class isn't known"));
                }
                write!(self.translated, "[:{name}:]").expect("writing to a string can't fail");
                self.rest = rest;
                continue;
            }
            let low = match self.class_member(missing)? {
                Member::Character(character) => character,
                Member::Class(class) => {
                    write!(self.translated, "[{class}]").expect("writing to a string can't fail");
                    continue;
                }
            };
            self.literal(low);
            // A `-` at the end is an ordinary character.
            if self.rest.starts_with('-') && !self.rest.starts_with("-]") && self.rest.len() > 1 {
                self.next();
                match self.class_member(missing)? {
                    Member::Character(high) if high >= low => {
                        self.translated.push('-');
                        self.literal(high);
                    }
                    _ => return Err(self.invalid("a range of characters isn't valid")),
                }
            }
        }
        self.next();
        self.translated.push(']');
        Ok(())
    }

    fn class_member(&mut self, missing: &str) -> Result<Member, Problem> {
        match self.next().ok_or_else(|| self.invalid(missing))? {
            '\\' => self.member_escape(),
            character => Ok(Member::Character(character)),
        }
    }
}

fn unsupported(name: &str) -> Problem {
    let known: &'static Known = names::find(Kind::Form, name).expect("the name is in the list");
    Problem::Unsupported(known)
}

#[cfg(test)]
mod tests {
    use super::{MAX_PATTERN_BYTES, Pattern};
    use crate::Problem;

    fn values(pattern: &str) -> Option<Vec<String>> {
        let pattern = Pattern::new(pattern).unwrap();
        Some(pattern.values()?.iter().map(ToString::to_string).collect())
    }

    #[test]
    fn lists_of_plain_values_are_not_compiled() {
        assert_eq!(values("web-01").unwrap(), ["web-01"]);
        assert_eq!(values("b|a|b").unwrap(), ["a", "b"]);
        assert_eq!(values("(b|a|)").unwrap(), ["", "a", "b"]);
        assert_eq!(values("").unwrap(), [""]);
        assert_eq!(
            values(r"10\.0\.0\.1:9100|a\|b|é").unwrap(),
            ["10.0.0.1:9100", "a|b", "é"]
        );
    }

    #[test]
    fn expressions_match_whole_values() {
        for (pattern, matching, others) in [
            ("web.*", &["web", "web-1", "web\n1"][..], &["a web", ""][..]),
            ("a|b.", &["a", "bc"], &["b", "ab.", "xbc"]),
            (".+", &["a", "é"], &[""]),
            ("(?i)WEB", &["web", "wEb"], &["webs"]),
            ("(?i:a)b", &["ab", "Ab"], &["AB"]),
            ("(?P<x>a)(?<y>b)", &["ab"], &["a"]),
            ("^a$", &["a"], &["a\n"]),
            ("(?m)a$\n^b", &["a\nb"], &["ab"]),
            ("(?-s)a.b", &["a b"], &["a\nb"]),
            (
                "a{2}|b{1,2}|c{3,}",
                &["aa", "b", "bb", "cccc"],
                &["a", "bbb", "cc"],
            ),
            (
                "a{|b{,2}|c{x}|d{01}",
                &["a{", "b{,2}", "c{x}", "d{01}"],
                &["a", "b", "bb", "d"],
            ),
            (r"\x41\x{e9}\.\-\_\<", &["Aé.-_<"], &["Aé.-_"]),
            (r"a+?b??", &["aaab", "a"], &["b"]),
            ("^*a", &["a"], &[]),
        ] {
            let compiled = Pattern::new(pattern).unwrap();
            assert_eq!(compiled.values(), None, "{pattern}");
            let compiled = compiled.compile();
            for value in matching {
                assert!(compiled.matches(value), "{pattern} on {value}");
            }
            for value in others {
                assert!(!compiled.matches(value), "{pattern} on {value}");
            }
        }
    }

    #[test]
    fn classes_mean_the_same_as_in_prometheus() {
        // `٣` is a digit, `é` is a letter, and U+2003 is a space, but only beyond ASCII.
        for (pattern, matching, others) in [
            (r"\d", "09", "a٣"),
            (r"\D", "a٣\n", "0"),
            (r"\w", "aZ0_", "é٣-"),
            (r"\W", "é-", "a"),
            (r"\s", " \t\n\r\u{c}", "\u{b}\u{2003}\u{a0}a"),
            (r"\S", "a\u{b}\u{2003}", " "),
            (r"[\d\s]", "5 ", "٣a"),
            (r"[^\w-]", "é ", "a-"),
            (r"[\Wa]", "aé", "b"),
            ("[a&&b]", "a&b", "c"),
            ("[[a]", "[a", "]b"),
            ("[a~~b]", "a~b", "c"),
            ("[]a]", "]a", "["),
            ("[^]a]", "b[", "]a"),
            ("[a-c-]", "abc-", "d"),
            ("[-a]", "-a", "b"),
            (r"[\]\\\-]", "]\\-", "a"),
            ("[+--]", "+,-", "a."),
            ("[[:alpha:]1]", "aZ1", "é2:"),
            ("[[:^alpha:]]", "1é", "a"),
            ("[[:space:]]", "\u{b} ", "\u{2003}"),
            (r"[\x41-\x{43}]", "ABC", "D"),
            ("[^a]", "\nb", "a"),
            ("(?i)[a-c]", "aC", "d"),
            ("[é-ü]", "éü", "a"),
        ] {
            let compiled = Pattern::new(pattern).unwrap();
            let compiled = compiled.compile();
            for character in matching.chars() {
                assert!(
                    compiled.matches(&character.to_string()),
                    "{pattern} on {character:?}"
                );
            }
            for character in others.chars() {
                assert!(
                    !compiled.matches(&character.to_string()),
                    "{pattern} on {character:?}"
                );
            }
        }
        for (pattern, matching, other) in [
            // Only ASCII letters are parts of words, so there is an edge next to `é`.
            (r"é\bb", "éb", "eb"),
            (r"e\Bb", "eb", "e b"),
        ] {
            let compiled = Pattern::new(pattern).unwrap();
            assert!(compiled.compile().matches(matching), "{pattern}");
            assert!(!compiled.compile().matches(other), "{pattern}");
        }
    }

    #[test]
    fn what_prometheus_refuses_is_refused() {
        for pattern in [
            "*",
            "+a",
            "a**",
            "a*?*",
            "a{2}{3}",
            "a{2,1}",
            "a{1001}",
            "a{99999999999}",
            "(a",
            "a)",
            "a)|(b",
            "(?x)a",
            "(?u)a",
            "(?",
            "(?i",
            "(?)",
            "(?i-)",
            "(?P<>a)",
            "(?P<a-b>c)",
            "(?P<a",
            "(?=a)",
            "[a",
            "[",
            "[]",
            "[^",
            "[b-a]",
            "[a-",
            r"[a-\d]",
            r"[\b]",
            "[[:foo:]]",
            r"\",
            r"a\1",
            r"\8",
            r"\y",
            r"\é",
            r"\x4",
            r"\x{}",
            r"\x{110000}",
            r"\xg1",
            r"\x{41",
            r"\u0041",
            r"\Z",
            "(|*)",
            "a|*",
            r"(a|b\)",
        ] {
            let problem = Pattern::new(pattern).unwrap_err();
            assert!(
                matches!(problem, Problem::Invalid(_)),
                "{pattern}: {problem:?}"
            );
            assert!(!problem.to_string().contains('\n'), "{problem}");
        }
        for pattern in [r"\Qa.b\E", r"a\E", r"\pL", r"\P{Greek}", r"[\pL]"] {
            let problem = Pattern::new(pattern).unwrap_err();
            assert!(
                matches!(problem, Problem::Unsupported(_)),
                "{pattern}: {problem:?}"
            );
        }
    }

    #[test]
    fn expressions_have_limits() {
        let longest = "a".repeat(MAX_PATTERN_BYTES - 1);
        assert!(Pattern::new(&format!("{longest}.")).is_ok());
        let problem = Pattern::new(&format!("{longest}a.")).unwrap_err();
        assert!(matches!(problem, Problem::TooLarge(_)), "{problem:?}");
        // A list isn't compiled, so it can be longer.
        let list = vec!["web-01"; MAX_PATTERN_BYTES].join("|");
        assert_eq!(values(&list).unwrap(), ["web-01"]);
        let problem = Pattern::new("(.{500}){500}").unwrap_err();
        assert!(
            problem.to_string().ends_with("it needs too much memory"),
            "{problem}"
        );
        let nested = format!("{}a{}", "(".repeat(2000), ")".repeat(2000));
        assert!(Pattern::new(&nested).is_err());
    }
}

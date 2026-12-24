//! Completion with the Tab key, and hints while typing.

use std::{borrow::Cow, iter};

use rustyline::{
    Context, Helper,
    completion::{Completer, FilenameCompleter, Pair},
    highlight::Highlighter,
    hint::{Hint, Hinter},
    validate::Validator,
};

use crate::{
    names::Names,
    output::colorize,
    syntax::{Following, following, split},
};

/// Helps while a command is typed.
pub struct CommandHelper {
    /// Whether to show hints. Without colors they would look like something that was typed.
    pub hints: bool,
    /// Knows what is in the database.
    pub names: Names,
}

impl Helper for CommandHelper {}
impl Validator for CommandHelper {}

impl Highlighter for CommandHelper {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(colorize(true, "90", hint))
    }
}

impl Completer for CommandHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        position: usize,
        _context: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let (before, after) = line.split_at(position);
        let beginning = split(before);
        if following(&beginning.words).arguments.first() == Some(&"<file>") {
            return FilenameCompleter::new().complete_path(line, position);
        }
        let (word, mut candidates) = complete(line, position);
        let Some((start, names)) = self.names.complete(&beginning, after) else {
            return Ok((word, candidates));
        };
        // Where a keyword is possible too, both start with the word.
        candidates.splice(0..0, names);
        Ok((word + start, candidates))
    }
}

impl Hinter for CommandHelper {
    type Hint = CommandHint;

    fn hint(&self, line: &str, position: usize, _context: &Context<'_>) -> Option<CommandHint> {
        if self.hints && position == line.len() {
            hint(line)
        } else {
            None
        }
    }
}

/// Text behind the cursor that shows how the command continues.
#[derive(Debug, Eq, PartialEq)]
pub struct CommandHint {
    /// What is shown.
    text: String,
    /// How much of it the right arrow key inserts. Names of arguments are only shown.
    insert: usize,
}

impl Hint for CommandHint {
    fn display(&self) -> &str {
        &self.text
    }

    fn completion(&self) -> Option<&str> {
        (self.insert > 0).then(|| &self.text[..self.insert])
    }
}

/// Returns where the word at the cursor starts, and what it can be.
fn complete(line: &str, position: usize) -> (usize, Vec<Pair>) {
    let (before, after) = line.split_at(position);
    let beginning = split(before);
    let start = position - beginning.current.len();
    let mut keywords = following(&beginning.words).keywords;
    let deletes = |word: &&str| word.eq_ignore_ascii_case("DELETE");
    if beginning.current.is_empty() && beginning.words.first().is_some_and(deletes) {
        // `ALL` is the only keyword there, and nobody should get that for asking what comes next.
        keywords = &[];
    }
    let candidates = matching(keywords, beginning.current).map(|keyword| {
        let ends_command = following_word(&beginning.words, keyword).is_empty();
        let keyword = in_case_of(line, keyword);
        let space = if ends_command || after.starts_with(' ') {
            ""
        } else {
            " "
        };
        Pair {
            replacement: format!("{keyword}{space}"),
            display: keyword,
        }
    });
    (start, candidates.collect())
}

/// Returns what is missing after the line.
fn hint(line: &str) -> Option<CommandHint> {
    let beginning = split(line);
    let (words, current) = (&beginning.words, beginning.current);
    if beginning.in_labels || (words.is_empty() && current.is_empty()) {
        return None;
    }

    let expected = following(words);
    let (rest, missing) = if current.is_empty() {
        (String::new(), expected)
    } else if expected.keywords.is_empty() {
        (String::new(), following_word(words, current))
    } else {
        let mut candidates = matching(expected.keywords, current);
        let (Some(keyword), None) = (candidates.next(), candidates.next()) else {
            return None;
        };
        let rest = in_case_of(line, &keyword[current.len()..]);
        (rest, following_word(words, keyword))
    };

    let mut text = rest;
    let mut insert = text.len();
    if !missing.arguments.is_empty() {
        if !current.is_empty() {
            text.push(' ');
            // Without a rest, the space only separates the hint from what was typed.
            insert = if insert > 0 { text.len() } else { 0 };
        }
        text.push_str(&missing.arguments.join(" "));
    }
    (!text.is_empty()).then_some(CommandHint { text, insert })
}

fn following_word(words: &[&str], word: &str) -> Following {
    let words: Vec<&str> = words.iter().copied().chain(iter::once(word)).collect();
    following(&words)
}

/// Returns the keywords that start with these letters, in upper or lower case.
fn matching<'a>(
    keywords: &'static [&'static str],
    start: &'a str,
) -> impl Iterator<Item = &'static str> + use<'a> {
    keywords.iter().copied().filter(|keyword| {
        keyword
            .get(..start.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(start))
    })
}

/// Writes a keyword in lower case if the line starts like that.
fn in_case_of(line: &str, keyword: &str) -> String {
    if line
        .trim_start()
        .starts_with(|first: char| first.is_ascii_lowercase())
    {
        keyword.to_ascii_lowercase()
    } else {
        keyword.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use rustyline::hint::Hint as _;

    use super::{complete, hint};
    use crate::syntax::COMMANDS;

    /// Presses Tab where the `|` is, and returns the resulting lines.
    fn press_tab(line: &str) -> Vec<String> {
        let position = line.find('|').expect("a cursor");
        let line = line.replace('|', "");
        let (start, candidates) = complete(&line, position);
        candidates
            .iter()
            .map(|candidate| {
                let (before, after) = (&line[..start], &line[position..]);
                format!("{before}{}|{after}", candidate.replacement)
            })
            .collect()
    }

    #[test]
    fn completes_commands() {
        assert_eq!(press_tab("W|"), ["WRITE |"]);
        assert_eq!(press_tab("PI|"), ["PING|"]);
        assert_eq!(press_tab("  q|"), ["  query |", "  quit|"]);
        assert_eq!(press_tab("W| cpu 1 2"), ["WRITE| cpu 1 2"]);
        assert_eq!(press_tab("|").len(), COMMANDS.len());
        assert_eq!(press_tab("X|"), Vec::<String>::new());
        assert_eq!(press_tab("é|"), Vec::<String>::new());
    }

    #[test]
    fn completes_arguments() {
        assert_eq!(
            press_tab("EXPLAIN |"),
            [
                "EXPLAIN QUERY |",
                "EXPLAIN DELETE |",
                "EXPLAIN RETENTION |",
                "EXPLAIN MERGE|"
            ]
        );
        assert_eq!(press_tab("EXPLAIN d|"), ["EXPLAIN DELETE |"]);
        assert_eq!(press_tab("RETENTION s|"), ["RETENTION SET |"]);
        assert_eq!(
            press_tab("retention set cpu |"),
            ["retention set cpu forever|"]
        );
        assert_eq!(press_tab("QUERY cpu 0 9 a|"), ["QUERY cpu 0 9 AVG |"]);
        assert_eq!(press_tab("query cpu 0 9 A|"), ["query cpu 0 9 avg |"]);
        assert_eq!(
            press_tab("QUERY cpu 0 9 M|"),
            ["QUERY cpu 0 9 MIN |", "QUERY cpu 0 9 MAX |"]
        );
        assert_eq!(
            press_tab("QUERY cpu 0 9 AVG |"),
            [
                "QUERY cpu 0 9 AVG EVERY |",
                "QUERY cpu 0 9 AVG BY |",
                "QUERY cpu 0 9 AVG COMBINED|"
            ]
        );
        assert_eq!(
            press_tab(r#"QUERY cpu{host="a b"} 0 9 L|"#),
            [r#"QUERY cpu{host="a b"} 0 9 LAST |"#]
        );
    }

    #[test]
    fn knows_no_names_without_the_server() {
        for line in [
            "WRITE |",
            "WRITE c|",
            "RANGE cpu |",
            r#"QUERY cpu{host="a |"#,
        ] {
            assert_eq!(press_tab(line), Vec::<String>::new(), "{line}");
        }
    }

    #[test]
    fn hints_at_what_is_missing() {
        for (line, expected) in [
            ("WRITE", " <series> <time> <value>"),
            ("WRITE ", "<series> <time> <value>"),
            ("WRITE cpu", " <time> <value>"),
            ("WRITE cpu ", "<time> <value>"),
            ("w", "rite <series> <time> <value>"),
            ("PIN", "G"),
            ("EXPLAIN QUERY ", "<selector> <start> <end> [<operation>]"),
            ("QUERY cpu 0 9 ", "[<operation>]"),
            ("QUERY cpu 0 9", " [<operation>]"),
            (
                "QUERY cpu 0 9 A",
                "VG [EVERY <period>] [BY <label>,... | COMBINED]",
            ),
        ] {
            assert_eq!(hint(line).expect(line).display(), expected, "{line}");
        }
        for line in [
            "",
            "  ",
            "PING",
            "PING ",
            "Q",
            "E",
            "DROP",
            "DROP cpu",
            "WRITE cpu 1 2",
            "QUERY cpu 0 9 M",
            r#"WRITE cpu{host="a"#,
        ] {
            assert_eq!(hint(line), None, "{line}");
        }
    }

    #[test]
    fn the_tab_key_never_makes_a_deletion_larger() {
        let completed = |line: &str| {
            let words = complete(line, line.len()).1.into_iter();
            words.map(|pair| pair.replacement).collect::<Vec<_>>()
        };
        for line in ["DELETE ", "delete cpu ", "DELETE MATCHING cpu "] {
            assert!(completed(line).is_empty(), "{line}");
        }
        assert_eq!(completed("DELETE cpu A"), ["ALL"]);
        assert_eq!(completed("DELETE MAT"), ["MATCHING "]);
    }

    #[test]
    fn inserts_only_keywords() {
        let inserted = |line| hint(line).and_then(|hint| hint.completion().map(str::to_owned));
        assert_eq!(inserted("W").as_deref(), Some("RITE "));
        assert_eq!(inserted("PIN").as_deref(), Some("G"));
        assert_eq!(inserted("WRITE"), None);
        assert_eq!(inserted("WRITE "), None);
        assert_eq!(inserted("QUERY cpu 0 9"), None);
    }
}

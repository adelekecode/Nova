//! Splits a query into words, numbers, texts, and symbols, one at a time.

use std::{borrow::Cow, sync::LazyLock};

use regex::Regex;

use crate::error::quote;

/// The smallest parts of a query.
#[derive(Clone, Debug, PartialEq)]
pub enum Token<'a> {
    /// The query ends here.
    End,
    /// A name or a keyword. Which of them it is depends on where it stands.
    Word(&'a str),
    /// A quoted text, without its quotes and escapes.
    Text(Cow<'a, str>),
    Number(f64),
    /// A duration with units, such as `1h30m`, in milliseconds.
    Duration(i64),
    Symbol(&'static str),
}

/// A problem with a token, and where it starts in the query.
pub type LexerError = (usize, String);

#[derive(Debug)]
pub struct Lexer<'a> {
    text: &'a str,
    position: usize,
    /// Within `{}`, every word is a name, and names have no colon.
    in_braces: bool,
    /// Within `[]`, a colon is a symbol.
    in_brackets: bool,
}

/// Longer ones come first, so that `<=` isn't read as `<`.
const SYMBOLS: &[&str] = &[
    "==", "=~", "!=", "!~", "<=", ">=", "</", ">/", "=", "<", ">", "+", "-", "*", "/", "%", "^",
    "(", ")", "{", "}", "[", "]", ",", ":", "@",
];

/// The units of durations in milliseconds, in the only order in which they may follow each other.
const UNITS: &[(&str, i64)] = &[
    ("y", 365 * 86_400_000),
    ("w", 7 * 86_400_000),
    ("d", 86_400_000),
    ("h", 3_600_000),
    ("m", 60_000),
    ("s", 1_000),
    ("ms", 1),
];

/// Prometheus counts durations in nanoseconds, with 64 bits.
pub const MAX_DURATION_MS: i64 = i64::MAX / 1_000_000;

impl<'a> Lexer<'a> {
    pub const fn new(text: &'a str) -> Self {
        Self {
            text,
            position: 0,
            in_braces: false,
            in_brackets: false,
        }
    }

    /// Returns the next token with its start and its end.
    pub fn next(&mut self) -> Result<(Token<'a>, usize, usize), LexerError> {
        self.skip_spaces_and_comments();
        let start = self.position;
        let token = self.token()?;
        Ok((token, start, self.position))
    }

    fn skip_spaces_and_comments(&mut self) {
        loop {
            let rest = self.rest().trim_start_matches([' ', '\t', '\n', '\r']);
            self.position = self.text.len() - rest.len();
            if !rest.starts_with('#') {
                return;
            }
            self.position += rest.find(['\n', '\r']).unwrap_or(rest.len());
        }
    }

    fn rest(&self) -> &'a str {
        &self.text[self.position..]
    }

    /// Moves past as many characters as fit, and returns them.
    fn take_while(&mut self, fits: impl Fn(char) -> bool) -> &'a str {
        let rest = self.rest();
        let length = rest.find(|c| !fits(c)).unwrap_or(rest.len());
        self.position += length;
        &rest[..length]
    }

    fn token(&mut self) -> Result<Token<'a>, LexerError> {
        let rest = self.rest();
        let Some(first) = rest.chars().next() else {
            return Ok(Token::End);
        };
        match first {
            '"' | '\'' => self.quoted(first),
            '`' => self.raw(),
            _ if is_name_start(first) => Ok(Token::Word(self.word())),
            ':' if !self.in_braces && !self.in_brackets => Ok(Token::Word(self.word())),
            '0'..='9' => self.number(),
            '.' if rest[1..].starts_with(|c: char| c.is_ascii_digit()) => self.number(),
            _ => self.symbol(first),
        }
    }

    fn symbol(&mut self, first: char) -> Result<Token<'a>, LexerError> {
        let rest = self.rest();
        let Some(symbol) = SYMBOLS.iter().find(|symbol| rest.starts_with(**symbol)) else {
            let message = format!(
                "unexpected character {}",
                quote(first.encode_utf8(&mut [0; 4]))
            );
            return Err((self.position, message));
        };
        match *symbol {
            "{" => self.in_braces = true,
            "}" => self.in_braces = false,
            "[" => self.in_brackets = true,
            "]" => self.in_brackets = false,
            _ => {}
        }
        self.position += symbol.len();
        Ok(Token::Symbol(symbol))
    }

    fn word(&mut self) -> &'a str {
        let colon = !self.in_braces && !self.in_brackets;
        self.take_while(|c| {
            is_name_start(c) || c.is_ascii_digit() || c == '.' || (c == ':' && colon)
        })
    }

    /// Reads a number or a duration. Both start with a digit and go on until something else follows.
    fn number(&mut self) -> Result<Token<'a>, LexerError> {
        let start = self.position;
        let mut written = self.take_while(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        // The sign of an exponent belongs to the number, but `0x1e+1` is an addition.
        let is_hex = written.starts_with("0x") || written.starts_with("0X");
        if written.ends_with(['e', 'E']) && !is_hex && self.rest().starts_with(['+', '-']) {
            self.position += 1;
            self.take_while(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
            written = &self.text[start..self.position];
        }
        if let Some(number) = parse_number(written) {
            return Ok(Token::Number(number));
        }
        match parse_duration(written) {
            Some(Ok(milliseconds)) => Ok(Token::Duration(milliseconds)),
            Some(Err(message)) => Err((start, message)),
            None => Err((
                start,
                format!("{} isn't a number or a duration", quote(written)),
            )),
        }
    }

    /// Reads a text between backticks, in which nothing has a special meaning.
    fn raw(&mut self) -> Result<Token<'a>, LexerError> {
        let start = self.position;
        let Some(length) = self.rest()[1..].find('`') else {
            return Err((start, "this text has no end. A ` is missing".to_owned()));
        };
        self.position += length + 2;
        Ok(Token::Text(Cow::Borrowed(
            &self.text[start + 1..=start + length],
        )))
    }

    fn quoted(&mut self, quote: char) -> Result<Token<'a>, LexerError> {
        let start = self.position;
        self.position += 1;
        let mut bytes = Vec::new();
        loop {
            let plain = self.take_while(|c| c != quote && c != '\\' && c != '\n');
            let next = self.rest().chars().next();
            if next == Some(quote) && bytes.is_empty() {
                self.position += 1;
                return Ok(Token::Text(Cow::Borrowed(plain)));
            }
            bytes.extend_from_slice(plain.as_bytes());
            match next {
                Some('\\') => self.escape(quote, &mut bytes)?,
                Some('\n') | None => {
                    return Err((start, format!("this text has no end. A {quote} is missing")));
                }
                Some(_) => break,
            }
        }
        self.position += 1;
        // `\xff` is a single byte, so escapes can spell something that isn't UTF-8.
        String::from_utf8(bytes)
            .map(|text| Token::Text(Cow::Owned(text)))
            .map_err(|_| {
                (
                    start,
                    "the escapes in this text aren't valid UTF-8".to_owned(),
                )
            })
    }

    /// Reads an escape such as `\n` or `é`, and adds what it stands for.
    fn escape(&mut self, quote: char, bytes: &mut Vec<u8>) -> Result<(), LexerError> {
        let start = self.position;
        let invalid = || (start, "invalid escape in a text".to_owned());
        let mut characters = self.rest()[1..].chars();
        let kind = characters.next().ok_or_else(invalid)?;
        self.position += 1 + kind.len_utf8();
        let byte = match kind {
            'a' => Some(0x07),
            'b' => Some(0x08),
            'f' => Some(0x0c),
            'n' => Some(b'\n'),
            'r' => Some(b'\r'),
            't' => Some(b'\t'),
            'v' => Some(0x0b),
            '\\' => Some(b'\\'),
            _ if kind == quote => u8::try_from(quote).ok(),
            _ => None,
        };
        if let Some(byte) = byte {
            bytes.push(byte);
            return Ok(());
        }
        let (digits, radix) = match kind {
            '0'..='7' => (3, 8),
            'x' => (2, 16),
            'u' => (4, 16),
            'U' => (8, 16),
            _ => return Err(invalid()),
        };
        // The first digit of an octal number is what selected it.
        self.position -= usize::from(radix == 8);
        let written = self.rest().get(..digits).ok_or_else(invalid)?;
        if !written.chars().all(|c| c.is_digit(radix)) {
            return Err(invalid());
        }
        self.position += digits;
        let code = u32::from_str_radix(written, radix).map_err(|_| invalid())?;
        if matches!(kind, 'u' | 'U') {
            let character = char::from_u32(code).ok_or_else(invalid)?;
            bytes.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            bytes.push(u8::try_from(code).map_err(|_| invalid())?);
        }
        Ok(())
    }
}

/// Whether a name may start with this character: a letter of any script, or `_`.
fn is_name_start(character: char) -> bool {
    // `char::is_alphabetic` also includes some marks, which Prometheus doesn't accept.
    static LETTER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\p{L}$").expect("the expression is valid"));
    character == '_'
        || character.is_ascii_alphabetic()
        || (!character.is_ascii()
            && character.is_alphabetic()
            && LETTER.is_match(character.encode_utf8(&mut [0; 4])))
}

/// Reads a number as Go does, where `0x1F` is 31 and `017` is 15.
fn parse_number(written: &str) -> Option<f64> {
    if !underscores_are_between_digits(written) {
        return None;
    }
    let digits: String = written.chars().filter(|c| *c != '_').collect();
    if let Some(hex) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        return whole_number(hex, 16);
    }
    if digits.len() > 1
        && digits.starts_with('0')
        && let Some(octal) = whole_number(&digits, 8)
    {
        return Some(octal);
    }
    if !digits.starts_with(|c: char| c.is_ascii_digit() || c == '.')
        || !digits
            .chars()
            .all(|c| matches!(c, '0'..='9' | '.' | 'e' | 'E' | '+' | '-'))
    {
        return None;
    }
    digits
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
}

/// Reads a whole number with 64 bits. Larger ones have another meaning, or none.
fn whole_number(digits: &str, radix: u32) -> Option<f64> {
    let starts_with_digit = digits.starts_with(|c: char| c.is_digit(radix));
    let number = i64::from_str_radix(digits, radix).ok()?;
    // This rounds to the nearest number, as Go does.
    #[expect(clippy::cast_precision_loss)]
    starts_with_digit.then_some(number as f64)
}

/// Whether each `_` has a digit on both sides. The `0x` of a hexadecimal number counts as one.
fn underscores_are_between_digits(written: &str) -> bool {
    let hex = written.starts_with("0x") || written.starts_with("0X");
    let is_digit = |byte: Option<&u8>| {
        byte.is_some_and(|byte| byte.is_ascii_digit() || (hex && byte.is_ascii_hexdigit()))
    };
    let bytes = written.as_bytes();
    bytes.iter().enumerate().all(|(index, byte)| {
        *byte != b'_'
            || ((is_digit(bytes[..index].last()) || (hex && index == 2))
                && is_digit(bytes.get(index + 1)))
    })
}

/// Reads a duration such as `1h30m`, in milliseconds. Returns `None` if it isn't written like one.
///
/// # Errors
///
/// Says that it is longer than Prometheus allows.
#[must_use]
pub fn parse_duration(written: &str) -> Option<Result<i64, String>> {
    if written.is_empty() {
        return None;
    }
    let mut rest = written;
    let mut allowed = UNITS;
    let mut total = Some(0_i64);
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let (number, after) = rest.split_at(digits);
        let letters = after
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(after.len());
        let (unit, after) = after.split_at(letters);
        let index = allowed.iter().position(|(name, _)| *name == unit)?;
        if digits == 0 {
            return None;
        }
        total = total.and_then(|total| {
            number
                .parse::<i64>()
                .ok()?
                .checked_mul(allowed[index].1)?
                .checked_add(total)
        });
        allowed = &allowed[index + 1..];
        rest = after;
    }
    Some(
        total
            .filter(|total| *total <= MAX_DURATION_MS)
            .ok_or_else(|| format!("the duration {} is too long", quote(written))),
    )
}

#[cfg(test)]
mod tests {
    use super::{Lexer, MAX_DURATION_MS, Token};

    fn tokens(text: &str) -> Result<Vec<Token<'_>>, (usize, String)> {
        let mut lexer = Lexer::new(text);
        let mut tokens = Vec::new();
        loop {
            match lexer.next()? {
                (Token::End, start, end) => {
                    assert_eq!((start, end), (text.len(), text.len()));
                    return Ok(tokens);
                }
                (token, start, end) => {
                    assert!(start < end, "{text} has an empty token");
                    tokens.push(token);
                }
            }
        }
    }

    #[test]
    fn numbers_are_read_as_go_does() {
        for (text, expected) in [
            ("1", 1.0),
            ("1.5", 1.5),
            (".5", 0.5),
            ("5.", 5.0),
            ("1e3", 1000.0),
            ("1E+3", 1000.0),
            ("2.5e-1", 0.25),
            ("0x1F", 31.0),
            ("0X1f", 31.0),
            ("0x1e", 30.0),
            ("017", 15.0),
            ("0755", 493.0),
            ("08", 8.0),
            ("018.5", 18.5),
            ("1_000", 1000.0),
            ("0x_1F", 31.0),
            ("1_0.2_5", 10.25),
            ("9223372036854775808", 9_223_372_036_854_775_808.0),
            ("0", 0.0),
            ("00", 0.0),
        ] {
            assert_eq!(tokens(text), Ok(vec![Token::Number(expected)]), "{text}");
        }
        let sum = vec![Token::Number(30.0), Token::Symbol("+"), Token::Number(1.0)];
        assert_eq!(tokens("0x1e+1"), Ok(sum));
    }

    #[test]
    fn what_is_almost_a_number_is_refused() {
        for text in [
            "1e",
            "1e+",
            "1.2.3",
            "1__0",
            "1_",
            "1._5",
            "1e_5",
            "1_.5",
            "1a",
            "0x",
            "0xg",
            "0x1.8",
            "1e999",
            "0xffffffffffffffff",
            "1inf",
            "1.5h",
            "5x",
            "1m1h",
            "1ms1s",
            "1s1s",
            "1h1",
            "1mm",
        ] {
            assert!(tokens(text).is_err(), "{text}: {:?}", tokens(text));
        }
    }

    #[test]
    fn durations_have_descending_units() {
        for (text, expected) in [
            ("5ms", 5),
            ("5s", 5_000),
            ("5m", 300_000),
            ("1h30m", 5_400_000),
            ("2d", 172_800_000),
            ("1w", 604_800_000),
            ("1y", 31_536_000_000),
            ("1y2w3d4h5m6s7ms", 33_019_506_007),
            ("0s", 0),
        ] {
            assert_eq!(tokens(text), Ok(vec![Token::Duration(expected)]), "{text}");
        }
        let longest = format!("{MAX_DURATION_MS}ms");
        assert_eq!(tokens(&longest), Ok(vec![Token::Duration(MAX_DURATION_MS)]));
        for text in [
            "9223372036855ms",
            "293y",
            "99999999999999999999s",
            "9223372036854775807y",
        ] {
            let (_, message) = tokens(text).unwrap_err();
            assert!(message.ends_with("is too long"), "{message}");
        }
    }

    #[test]
    fn texts_can_have_escapes() {
        for (text, expected) in [
            (r#""""#, ""),
            (r#""a b""#, "a b"),
            (r#""it's""#, "it's"),
            (r#"'say "x"'"#, "say \"x\""),
            (r#""\a\b\f\n\r\t\v\\\"""#, "\u{7}\u{8}\u{c}\n\r\t\u{b}\\\""),
            (r"'\''", "'"),
            (r#""\101\x42C\U00000044""#, "ABCD"),
            (r#""\xc3\xa9\303\251é""#, "ééé"),
            ("`a\\n\n\"b`", "a\\n\n\"b"),
            ("``", ""),
        ] {
            assert_eq!(
                tokens(text),
                Ok(vec![Token::Text(expected.into())]),
                "{text}"
            );
        }
        for text in [
            "\"",
            "'a",
            "`a",
            "\"a'",
            "\"a\nb\"",
            r#""\"#,
            r#""\""#,
            r#""\q""#,
            r#""\'""#,
            r#"'\"'"#,
            r#""\x4""#,
            r#""\xg0""#,
            r#""\400""#,
            r#""\08""#,
            r#""\ud800""#,
            r#""\U00110000""#,
            r#""\xff""#,
            r#""\x+1""#,
            r#""\é""#,
            r#""\xé""#,
        ] {
            assert!(tokens(text).is_err(), "{text}: {:?}", tokens(text));
        }
    }

    #[test]
    fn names_depend_on_where_they_stand() {
        let word = Token::Word;
        assert_eq!(tokens("a:b.c_1 :d"), Ok(vec![word("a:b.c_1"), word(":d")]));
        assert_eq!(tokens("größe"), Ok(vec![word("größe")]));
        assert_eq!(
            tokens("{a.b}c:d"),
            Ok(vec![
                Token::Symbol("{"),
                word("a.b"),
                Token::Symbol("}"),
                word("c:d")
            ])
        );
        assert_eq!(
            tokens("[5m:a]:b"),
            Ok(vec![
                Token::Symbol("["),
                Token::Duration(300_000),
                Token::Symbol(":"),
                word("a"),
                Token::Symbol("]"),
                word(":b")
            ])
        );
        // A mark that belongs to a letter isn't a letter itself, and neither is a Roman numeral.
        assert!(tokens("\u{903}").is_err());
        assert!(tokens("ⅷ").is_err());
    }

    #[test]
    fn comments_end_with_the_line() {
        let expected = Ok(vec![Token::Word("a"), Token::Symbol("+"), Token::Word("b")]);
        assert_eq!(tokens("a # it's \"x\n + # more\r b#"), expected);
        assert_eq!(tokens("#"), Ok(Vec::new()));
        assert_eq!(tokens(""), Ok(Vec::new()));
        assert!(tokens("a ; b").is_err());
        assert!(tokens("a\u{a0}b").is_err());
    }
}

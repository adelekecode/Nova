//! Reading requests and writing replies in RESP, the protocol of Redis, in its versions 2 and 3.
//!
//! Clients send every request as an array of strings. The server answers in the version that the
//! client chose with `HELLO`, which is 2 until then.

use std::io::Write as _;

use thiserror::Error;

/// Most arguments in one request. A request is also limited in bytes, but each argument costs memory
/// beyond its own bytes.
pub const MAX_ARGUMENTS: usize = 64 * 1024;
/// Longest line that announces a number, without its end. No number that is allowed needs more.
const MAX_HEADER_BYTES: usize = 16;

/// The version of RESP that a reply is written in.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Version {
    /// What every client understands.
    #[default]
    Two,
    /// Has types of its own for numbers, maps, and missing values.
    Three,
}

/// Why a request can't be read. Nothing after it can be understood either.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum MalformedRequest {
    /// It isn't an array of strings.
    #[error("Protocol error: expected an array of bulk strings")]
    Syntax,
    /// It announces more than is allowed.
    #[error("request is too large")]
    TooLarge,
}

/// A request at the start of some input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request<'a> {
    /// The command and its arguments. Empty requests are allowed, and need no reply.
    pub arguments: Vec<&'a [u8]>,
    /// How many bytes of the input it takes.
    pub length: usize,
}

/// What some input starts with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Start<'a> {
    /// A request that has arrived completely.
    Request(Request<'a>),
    /// A part of a request.
    Incomplete {
        /// How long the input must be at least before it is worth looking at it again. A large request
        /// that arrives in many pieces would otherwise be read from the start for each of them.
        needed: usize,
    },
}

/// Reads the request at the start of `input`.
///
/// What a request announces is checked before it arrives, so that at most `max_bytes` have to be kept
/// for one that is incomplete.
///
/// # Errors
///
/// Returns an error if no further input could make this a request of at most `max_bytes`.
pub fn read_request(input: &[u8], max_bytes: usize) -> Result<Start<'_>, MalformedRequest> {
    // Clients can end a list of commands with an empty line, or send an array that is missing.
    for empty in [b"\r\n".as_slice(), b"*-1\r\n"] {
        if input.starts_with(empty) {
            return Ok(Start::Request(Request {
                arguments: Vec::new(),
                length: empty.len(),
            }));
        }
        if !input.is_empty() && input != b"*" && empty.starts_with(input) {
            return Ok(Start::Incomplete {
                needed: input.len() + 1,
            });
        }
    }
    let mut reader = Reader { input, position: 0 };
    let Some(count) = reader.header(b'*')? else {
        return reader.incomplete(0, max_bytes);
    };
    if count > MAX_ARGUMENTS {
        return Err(MalformedRequest::TooLarge);
    }
    // Every argument takes at least the six bytes of an empty one.
    reader.require(count.saturating_mul(6), max_bytes)?;
    // Room for those whose bytes can be there already, so that an unfinished request reserves no more than it sent.
    let present = (reader.input.len() - reader.position) / 6;
    let mut arguments = Vec::with_capacity(count.min(present));
    for remaining in (0..count).rev() {
        let Some(length) = reader.header(b'$')? else {
            return reader.incomplete((remaining + 1) * 6, max_bytes);
        };
        let needed = length.saturating_add(2 + remaining * 6);
        reader.require(needed, max_bytes)?;
        let Some(argument) = reader
            .input
            .get(reader.position..reader.position + length + 2)
        else {
            return Ok(Start::Incomplete {
                needed: reader.position + needed,
            });
        };
        let Some(argument) = argument.strip_suffix(b"\r\n") else {
            return Err(MalformedRequest::Syntax);
        };
        reader.position += length + 2;
        arguments.push(argument);
    }
    Ok(Start::Request(Request {
        arguments,
        length: reader.position,
    }))
}

struct Reader<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    /// Reads a line such as `$12`, or returns `None` if its end is missing.
    fn header(&mut self, kind: u8) -> Result<Option<usize>, MalformedRequest> {
        let rest = &self.input[self.position..];
        let Some((&found, rest)) = rest.split_first() else {
            return Ok(None);
        };
        if found != kind {
            return Err(MalformedRequest::Syntax);
        }
        let Some(end) = rest.iter().position(|&byte| byte == b'\r') else {
            let is_number = rest.iter().all(u8::is_ascii_digit) && rest.len() <= MAX_HEADER_BYTES;
            return if is_number {
                Ok(None)
            } else {
                Err(MalformedRequest::Syntax)
            };
        };
        let digits = &rest[..end];
        if digits.is_empty() || end > MAX_HEADER_BYTES || !digits.iter().all(u8::is_ascii_digit) {
            return Err(MalformedRequest::Syntax);
        }
        let number = digits.iter().fold(0_usize, |number, digit| {
            number
                .saturating_mul(10)
                .saturating_add(usize::from(digit - b'0'))
        });
        match rest.get(end + 1) {
            None => Ok(None),
            Some(b'\n') => {
                self.position += end + 3;
                Ok(Some(number))
            }
            Some(_) => Err(MalformedRequest::Syntax),
        }
    }

    /// Fails if the request needs more than is allowed, given that `bytes` are still to come.
    fn require(&self, bytes: usize, max_bytes: usize) -> Result<(), MalformedRequest> {
        if self.position.saturating_add(bytes) > max_bytes {
            return Err(MalformedRequest::TooLarge);
        }
        Ok(())
    }

    /// The result for a request that ends in the middle of a header, at which at least `bytes` follow.
    fn incomplete(&self, bytes: usize, max_bytes: usize) -> Result<Start<'a>, MalformedRequest> {
        let rest = self.input.len() - self.position;
        let bytes = bytes.max(rest + 1);
        self.require(bytes, max_bytes)?;
        Ok(Start::Incomplete {
            needed: self.position + bytes,
        })
    }
}

/// An answer to a request.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// A short text, such as `OK`.
    Simple(String),
    /// Why a command failed. Starts with a word in capital letters by which programs can tell.
    Error(String),
    /// A whole number, such as a timestamp.
    Integer(i64),
    /// A measured value.
    Double(f64),
    /// Any text.
    Bulk(String),
    /// Any bytes, which don't have to be text.
    Bytes(Vec<u8>),
    /// There is no answer.
    Null,
    /// Several replies.
    Array(Vec<Reply>),
    /// Names with values. Version 2 has no maps, so it gets an array of both in turns.
    Map(Vec<(Reply, Reply)>),
    /// A reply that a [`Writer`] wrote, in the version that it is sent in.
    Written(Vec<u8>),
}

impl Reply {
    /// A successful reply without any more information.
    #[must_use]
    pub fn ok() -> Self {
        Self::Simple("OK".to_owned())
    }

    /// Adds this reply to `output` in the given version.
    pub fn write(&self, version: Version, output: &mut Vec<u8>) {
        match (self, version) {
            (Self::Simple(text), _) => push_line(output, '+', text),
            (Self::Error(text), _) => push_line(output, '-', text),
            (Self::Integer(number), _) => push_number(output, b':', *number),
            (Self::Bulk(text), _) => push_bytes(output, text.as_bytes()),
            (Self::Bytes(bytes), _) => push_bytes(output, bytes),
            (Self::Null, Version::Two) => output.extend_from_slice(b"$-1\r\n"),
            (Self::Null, Version::Three) => output.extend_from_slice(b"_\r\n"),
            // As Redis writes values of time series in version 2.
            (Self::Double(value), Version::Two) => push_double(output, b'+', *value),
            (Self::Double(value), Version::Three) => push_double(output, b',', *value),
            (Self::Array(items), _) => {
                push_number(output, b'*', items.len());
                for item in items {
                    item.write(version, output);
                }
            }
            (Self::Map(entries), _) => {
                match version {
                    Version::Two => push_number(output, b'*', entries.len() * 2),
                    Version::Three => push_number(output, b'%', entries.len()),
                }
                for (name, value) in entries {
                    name.write(version, output);
                    value.write(version, output);
                }
            }
            (Self::Written(bytes), _) => output.extend_from_slice(bytes),
        }
    }
}

/// Writes a reply part by part, as [`Reply::write`] would write it, without a [`Reply`] for each part. Long answers
/// take much less work and memory so.
pub struct Writer {
    output: Vec<u8>,
    version: Version,
}

impl Writer {
    /// Starts a reply of about `capacity` bytes.
    #[must_use]
    pub fn new(version: Version, capacity: usize) -> Self {
        Self {
            output: Vec::with_capacity(capacity),
            version,
        }
    }

    /// The version that the reply is written in.
    #[must_use]
    pub const fn version(&self) -> Version {
        self.version
    }

    /// Starts an array of `items`, which are written next.
    pub fn array(&mut self, items: usize) {
        push_number(&mut self.output, b'*', items);
    }

    /// Starts a map of `entries`, whose names and values are written next, in turns.
    pub fn map(&mut self, entries: usize) {
        match self.version {
            Version::Two => push_number(&mut self.output, b'*', entries * 2),
            Version::Three => push_number(&mut self.output, b'%', entries),
        }
    }

    /// Writes any text, as [`Reply::Bulk`].
    pub fn bulk(&mut self, text: &str) {
        push_bytes(&mut self.output, text.as_bytes());
    }

    /// Writes a whole number, as [`Reply::Integer`].
    pub fn integer(&mut self, number: i64) {
        push_number(&mut self.output, b':', number);
    }

    /// Writes a value, as [`Reply::Double`].
    pub fn double(&mut self, value: f64) {
        Reply::Double(value).write(self.version, &mut self.output);
    }

    /// Writes a reply that was made as a whole.
    pub fn reply(&mut self, reply: &Reply) {
        reply.write(self.version, &mut self.output);
    }

    /// Returns the written reply.
    #[must_use]
    pub fn finish(self) -> Reply {
        Reply::Written(self.output)
    }
}

/// Adds text in a place that ends with the line. Line breaks in it become spaces.
fn push_line(output: &mut Vec<u8>, kind: char, text: &str) {
    output.push(kind as u8);
    output.extend(text.bytes().map(|byte| match byte {
        b'\r' | b'\n' => b' ',
        other => other,
    }));
    output.extend_from_slice(b"\r\n");
}

fn push_bytes(output: &mut Vec<u8>, bytes: &[u8]) {
    push_number(output, b'$', bytes.len());
    output.extend_from_slice(bytes);
    output.extend_from_slice(b"\r\n");
}

/// Adds a line with a whole number. Numbers have no line breaks, so they are written as they are, without a
/// string of their own.
fn push_number(output: &mut Vec<u8>, kind: u8, number: impl itoa::Integer) {
    output.push(kind);
    output.extend_from_slice(itoa::Buffer::new().format(number).as_bytes());
    output.extend_from_slice(b"\r\n");
}

/// Adds a line with a value, with as few digits as are needed to read it back.
fn push_double(output: &mut Vec<u8>, kind: u8, value: f64) {
    output.push(kind);
    if value.is_nan() {
        output.extend_from_slice(b"nan");
    } else if value.is_infinite() {
        output.extend_from_slice(if value > 0.0 { b"inf" } else { b"-inf" });
    } else if !push_short_decimal(output, value) {
        let mut buffer = ryu::Buffer::new();
        let written = buffer.format_finite(value);
        if significant_digits(written) < 16 {
            push_decimal(output, written);
        } else {
            // Two numbers of 16 or 17 digits can be equally close to the value. Rust takes the larger one and Ryū the
            // even one, so these are written as Rust writes them. Shorter ones can't be: their next neighbor is
            // further from the value than the next value is.
            let _ = write!(output, "{value}");
        }
    }
    output.extend_from_slice(b"\r\n");
}

/// Adds a value that is a whole number of millionths or of a larger power of ten below one, with at most 15
/// significant digits, such as `12.25` or `-0.003`, and returns whether it was one. Most measurements are.
///
/// The value is written as the decimal with the fewest places that reads back as the value. A decimal of at most 15
/// digits is the only one of its length or shorter that reads back as its value, so it is also what Rust's `{}` and
/// Ryū write.
fn push_short_decimal(output: &mut Vec<u8>, value: f64) -> bool {
    const POWERS: [(f64, u64); 7] = [
        (1.0, 1),
        (10.0, 10),
        (100.0, 100),
        (1e3, 1_000),
        (1e4, 10_000),
        (1e5, 100_000),
        (1e6, 1_000_000),
    ];
    // Zero has a sign that this way of writing would lose.
    if value == 0.0 {
        return false;
    }
    let magnitude = value.abs();
    for (places, &(power, whole_power)) in POWERS.iter().enumerate() {
        let scaled = (magnitude * power).round();
        if scaled >= 1e15 {
            return false;
        }
        // Dividing a whole number below 2^53 by a power of ten up to 10^22 is rounded once, so this is the value
        // that the decimal reads back as. Both are positive, so they are equal when their bits are.
        if (scaled / power).to_bits() != magnitude.to_bits() {
            continue;
        }
        // Whole and below 10^15, so this is exact.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let digits = scaled as u64;
        if value < 0.0 {
            output.push(b'-');
        }
        let mut buffer = itoa::Buffer::new();
        output.extend_from_slice(buffer.format(digits / whole_power).as_bytes());
        if places > 0 {
            output.push(b'.');
            let fraction = buffer.format(digits % whole_power).as_bytes();
            output.extend(std::iter::repeat_n(b'0', places - fraction.len()));
            output.extend_from_slice(fraction);
        }
        return true;
    }
    false
}

/// Counts the digits of a written number from the first that isn't zero to the last that isn't.
fn significant_digits(written: &str) -> usize {
    let mantissa = written.split(['e', 'E']).next().unwrap_or(written);
    let digits = mantissa
        .trim_start_matches(['-', '0', '.'])
        .trim_end_matches(['0', '.']);
    digits.bytes().filter(u8::is_ascii_digit).count()
}

/// Adds a value that is written with as few digits as are needed, such as `1.5`, `1e300` or `-2.5e-7`, without an
/// exponent, as Rust writes it with `{}`: `1.5`, `1` followed by 300 zeros, or `-0.00000025`.
fn push_decimal(output: &mut Vec<u8>, written: &str) {
    let (sign, unsigned) = written
        .strip_prefix('-')
        .map_or(("", written), |unsigned| ("-", unsigned));
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let exponent: isize = exponent.parse().unwrap_or(0);
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if exponent == 0 && !fraction.is_empty() && !fraction.ends_with('0') {
        // Most values, such as 12.25, are written the same either way.
        output.extend_from_slice(written.as_bytes());
        return;
    }
    // The digits without the point, and how many of them are before it.
    let digits = whole.bytes().chain(fraction.bytes());
    let leading = digits.clone().take_while(|&digit| digit == b'0').count();
    let digits: Vec<u8> = digits.skip(leading).collect();
    let point = whole.len().cast_signed() + exponent - leading.cast_signed();
    let digits = without_last_zeros(&digits);
    output.extend_from_slice(sign.as_bytes());
    if digits.is_empty() {
        output.push(b'0');
    } else if point <= 0 {
        output.extend_from_slice(b"0.");
        output.extend(std::iter::repeat_n(b'0', point.unsigned_abs()));
        output.extend_from_slice(digits);
    } else if point.unsigned_abs() >= digits.len() {
        output.extend_from_slice(digits);
        output.extend(std::iter::repeat_n(
            b'0',
            point.unsigned_abs() - digits.len(),
        ));
    } else {
        let (before, after) = digits.split_at(point.unsigned_abs());
        output.extend_from_slice(before);
        output.push(b'.');
        output.extend_from_slice(after);
    }
}

/// Leaves out the zeros at the end of digits.
fn without_last_zeros(digits: &[u8]) -> &[u8] {
    let end = digits.iter().rposition(|&digit| digit != b'0');
    &digits[..end.map_or(0, |last| last + 1)]
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{MAX_ARGUMENTS, MalformedRequest, Reply, Request, Start, Version};

    fn read_request(
        input: &[u8],
        max_bytes: usize,
    ) -> Result<Option<Request<'_>>, MalformedRequest> {
        match super::read_request(input, max_bytes)? {
            Start::Request(request) => Ok(Some(request)),
            Start::Incomplete { needed } => {
                assert!(needed > input.len() && needed <= max_bytes);
                Ok(None)
            }
        }
    }

    fn encode(arguments: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = format!("*{}\r\n", arguments.len()).into_bytes();
        for argument in arguments {
            bytes.extend(format!("${}\r\n", argument.len()).as_bytes());
            bytes.extend(argument);
            bytes.extend(b"\r\n");
        }
        bytes
    }

    fn written(reply: &Reply, version: Version) -> String {
        let mut output = Vec::new();
        reply.write(version, &mut output);
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn refuses_what_is_not_an_array_of_strings() {
        for input in [
            "PING\r\n",
            "*x\r\n",
            "\n",
            "\rP",
            "*-2\r\n",
            "*-1\n",
            "*1\n",
            "*\r\n",
            "*1\r$",
            "*1\r\n:5\r\n",
            "*1\r\n*1\r\n",
            "*1\r\n$-1\r\n",
            "*1\r\n$1\r\nabc",
            "*00000000000000001\r\n",
            "*1\r\n$+1\r\na\r\n",
        ] {
            let result = read_request(input.as_bytes(), 100);
            assert_eq!(result, Err(MalformedRequest::Syntax), "{input:?}");
        }
    }

    /// Otherwise, a client could make the server keep what can never become a request.
    #[test]
    fn refuses_what_is_too_large_before_it_arrives() {
        for input in [
            "*1\r\n$90\r\n",
            "*20\r\n",
            "*2\r\n$84\r\n",
            "*9999999999999999\r\n",
        ] {
            let result = read_request(input.as_bytes(), 100);
            assert_eq!(result, Err(MalformedRequest::TooLarge), "{input:?}");
        }
        let many = format!("*{}\r\n", MAX_ARGUMENTS + 1);
        let result = read_request(many.as_bytes(), usize::MAX);
        assert_eq!(result, Err(MalformedRequest::TooLarge));
        for input in ["*1\r\n$89\r\n", "*2\r\n$83\r\n"] {
            assert_eq!(read_request(input.as_bytes(), 100), Ok(None), "{input:?}");
        }
    }

    #[test]
    fn empty_requests_are_read() {
        let arguments = Vec::new();
        assert_eq!(
            read_request(b"*0\r\n*1", 100),
            Ok(Some(Request {
                arguments,
                length: 4
            }))
        );
        for empty in ["\r\n", "*-1\r\n"] {
            let request = read_request(empty.as_bytes(), 100).unwrap().unwrap();
            assert_eq!(request.arguments, [b""; 0]);
            assert_eq!(request.length, empty.len());
            for end in 1..empty.len() {
                assert_eq!(read_request(&empty.as_bytes()[..end], 100), Ok(None));
            }
        }
        assert_eq!(read_request(b"", 100), Ok(None));
    }

    #[test]
    fn replies_fit_the_version() {
        let reply = Reply::Map(vec![(
            Reply::Bulk("a".to_owned()),
            Reply::Array(vec![Reply::Integer(-5), Reply::Double(1.5), Reply::Null]),
        )]);
        assert_eq!(
            written(&reply, Version::Two),
            "*2\r\n$1\r\na\r\n*3\r\n:-5\r\n+1.5\r\n$-1\r\n"
        );
        assert_eq!(
            written(&reply, Version::Three),
            "%1\r\n$1\r\na\r\n*3\r\n:-5\r\n,1.5\r\n_\r\n"
        );
        for (value, text) in [
            (f64::NAN, ",nan\r\n"),
            (-f64::NAN, ",nan\r\n"),
            (f64::INFINITY, ",inf\r\n"),
            (f64::NEG_INFINITY, ",-inf\r\n"),
            (-0.0, ",-0\r\n"),
        ] {
            assert_eq!(written(&Reply::Double(value), Version::Three), text);
        }
    }

    #[test]
    fn numbers_and_lengths_are_written_exactly() {
        for (reply, version, text) in [
            (
                Reply::Integer(i64::MIN),
                Version::Two,
                ":-9223372036854775808\r\n",
            ),
            (
                Reply::Double(0.1 + 0.2),
                Version::Two,
                "+0.30000000000000004\r\n",
            ),
            (
                Reply::Double(1e300),
                Version::Three,
                &format!(",{}\r\n", 1e300),
            ),
            (Reply::Double(-f64::INFINITY), Version::Two, "+-inf\r\n"),
            (Reply::Array(Vec::new()), Version::Two, "*0\r\n"),
            (Reply::Map(Vec::new()), Version::Two, "*0\r\n"),
            (Reply::Map(Vec::new()), Version::Three, "%0\r\n"),
            (
                Reply::Bulk("é".repeat(6)),
                Version::Two,
                &format!("$12\r\n{}\r\n", "é".repeat(6)),
            ),
        ] {
            assert_eq!(written(&reply, version), text);
        }
    }

    /// Otherwise, text could be read as further replies.
    #[test]
    fn line_breaks_do_not_end_a_reply() {
        let error = Reply::Error("ERR a\r\n+OK\nb".to_owned());
        assert_eq!(written(&error, Version::Two), "-ERR a  +OK b\r\n");
        let bulk = Reply::Bulk("a\r\nb".to_owned());
        assert_eq!(written(&bulk, Version::Two), "$4\r\na\r\nb\r\n");
    }

    /// Otherwise, sending a large request byte by byte would keep the processor busy for seconds.
    #[test]
    fn a_request_in_pieces_is_not_looked_at_for_each() {
        let request = encode(&vec![b"1".to_vec(); 10_000]);
        let (mut looks, mut length) = (0, 1);
        while let Start::Incomplete { needed } =
            super::read_request(&request[..length], usize::MAX).unwrap()
        {
            looks += 1;
            length = needed;
        }
        assert_eq!(length, request.len());
        assert!(looks < 30, "{looks}");
    }

    /// Values are written as Rust writes them with `{}`, however small, large or odd they are.
    #[test]
    fn values_are_written_as_rust_writes_them() {
        let values = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.1,
            0.1 + 0.2,
            12.25,
            1e15,
            1e16,
            1e17,
            1.5e300,
            1e-5,
            1e-7,
            2.5e-7,
            -5e-324,
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            9_007_199_254_740_993.0,
            123_456.789,
            -0.05,
            0.000_001,
            0.000_000_1,
            100.0,
            999_999_999_999_999.0,
            99_999_999_999_999.9,
            9_999_999_999.999_99,
            1_234_567.891,
        ];
        for value in values {
            assert_eq!(
                written(&Reply::Double(value), Version::Two),
                format!("+{value}\r\n")
            );
        }
        for number in [0, -1, i64::MIN, i64::MAX] {
            assert_eq!(
                written(&Reply::Integer(number), Version::Two),
                format!(":{number}\r\n")
            );
        }
    }

    proptest! {
        #[test]
        fn any_value_is_written_as_rust_writes_it(
            bits in any::<u64>(),
            hundredths in any::<i32>(),
            // Values of 16 or 17 digits with few bits after the point, which are often halfway between two numbers.
            (whole, shift) in (1_u64 << 50..1 << 53, 1..12_i32),
            // Decimals with up to 17 digits and 8 places, on both sides of what is written without Ryū.
            (digits, places) in (-100_000_000_000_000_000_i64..100_000_000_000_000_000, 0..9_i32),
        ) {
            #[allow(clippy::cast_precision_loss)]
            let halfway = whole as f64 / 2_f64.powi(shift);
            #[allow(clippy::cast_precision_loss)]
            let decimal = digits as f64 / 10_f64.powi(places);
            for value in [f64::from_bits(bits), f64::from(hundredths) / 100.0, halfway, decimal] {
                if value.is_finite() {
                    prop_assert_eq!(written(&Reply::Double(value), Version::Three), format!(",{value}\r\n"));
                }
            }
        }

        /// Requests are read however they are cut, and never take bytes of the next one.
        #[test]
        fn requests_round_trip(
            arguments in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..30), 0..10),
            rest in prop::collection::vec(any::<u8>(), 0..10),
        ) {
            let bytes = encode(&arguments);
            let max_bytes = bytes.len();
            for end in 0..max_bytes {
                let start = super::read_request(&bytes[..end], max_bytes);
                let Ok(Start::Incomplete { needed }) = start else {
                    panic!("{end} bytes are no request");
                };
                // More than that would mean that a complete request has to wait for the next one.
                prop_assert!(end < needed && needed <= max_bytes);
            }
            let input = [bytes.as_slice(), &rest].concat();
            let request = read_request(&input, max_bytes).unwrap().unwrap();
            prop_assert_eq!(request.length, max_bytes);
            prop_assert_eq!(request.arguments, arguments);
            prop_assert_eq!(
                read_request(&input, max_bytes - 1),
                Err(MalformedRequest::TooLarge)
            );
        }

        #[test]
        fn never_asks_for_more_than_allowed(input in prop::collection::vec(any::<u8>(), 0..60)) {
            if read_request(&input, 40) == Ok(None) {
                prop_assert!(input.len() < 40);
            }
        }
    }
}

//! How HTTP writes parameters.

/// What a parameter takes besides the bytes of its name and value, once it is read: its place in the list, and the
/// least that an allocator gives each of them.
const PARAMETER_BYTES: usize = size_of::<(String, String)>() + 2 * 16;

/// Returns at most how much memory [`parse_parameters`] takes for some text. Many short parameters take many times
/// their bytes.
pub fn parsed_bytes(text: &str) -> usize {
    let count = text
        .split('&')
        .filter(|parameter| !parameter.is_empty())
        .count();
    count
        .saturating_mul(PARAMETER_BYTES)
        .saturating_add(text.len())
}

/// Reads the parameters of an address, or of a form. Returns `None` if one is malformed.
pub fn parse_parameters(text: &str) -> Option<Vec<(String, String)>> {
    let parameters = text.split('&').filter(|parameter| !parameter.is_empty());
    let parameters = parameters.map(|parameter| {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        Some((decode_parameter(name)?, decode_parameter(value)?))
    });
    parameters.collect()
}

fn decode_parameter(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        rest = after;
        bytes.push(match first {
            b'+' => b' ',
            b'%' => {
                let [high, low, after @ ..] = rest else {
                    return None;
                };
                rest = after;
                let digit = |byte: u8| char::from(byte).to_digit(16);
                u8::try_from(digit(*high)? * 16 + digit(*low)?).ok()?
            }
            byte => *byte,
        });
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::parse_parameters;

    #[test]
    fn reads_parameters() {
        let expected = [("q", "cpu{a=\"ü\"} 0 1"), ("", "x"), ("b", "")];
        let expected = expected.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let text = "q=cpu%7Ba%3D%22%C3%bc%22}+0%201&=x&&b";
        assert_eq!(parse_parameters(text), Some(expected.to_vec()));
        assert_eq!(parse_parameters(""), Some(Vec::new()));
        for text in ["q=%", "q=%2", "q=%2x", "q=%ff", "%g0=1"] {
            assert_eq!(parse_parameters(text), None, "{text}");
        }
    }
}

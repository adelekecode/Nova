//! How HTTP writes parameters and the names of hosts.

use std::net::IpAddr;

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

/// Returns whether a host is this machine under its own name, or an address. Nobody else decides what those stand for.
pub fn is_fixed_host(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix('[') {
        let Some((address, port)) = rest.split_once(']') else {
            return false;
        };
        return matches!(address.parse(), Ok(IpAddr::V6(_))) && is_port(port);
    }
    let end = host.find(':').unwrap_or(host.len());
    let (name, port) = host.split_at(end);
    let is_address = matches!(name.parse(), Ok(IpAddr::V4(_)));
    (is_address || name.eq_ignore_ascii_case("localhost")) && is_port(port)
}

fn is_port(text: &str) -> bool {
    text.is_empty()
        || text
            .strip_prefix(':')
            .is_some_and(|port| port.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{is_fixed_host, parse_parameters};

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

    #[test]
    fn only_some_hosts_are_fixed() {
        for host in [
            "localhost",
            "LOCALHOST:7424",
            "127.0.0.1:7424",
            "10.0.0.1",
            "[::1]:7424",
            "[::1]",
        ] {
            assert!(is_fixed_host(host), "{host}");
        }
        for host in [
            "",
            "example.com",
            "localhost.example.com",
            "127.0.0.1.example.com",
            "127.0.0.1:x",
            "127.0.0.1@example.com",
            "[::1",
            "[::1]x",
            "::1",
            "[example.com]",
        ] {
            assert!(!is_fixed_host(host), "{host}");
        }
    }
}

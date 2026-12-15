//! The login of requests over HTTP.

use nova_protocol::{DEFAULT_USER, Login};

/// Reads the user and the password of `Authorization: Basic`. Without the name of a user, it is the default one.
pub fn parse_login(header: &str) -> Option<Login> {
    let (scheme, text) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }
    let text = String::from_utf8(decode_base64(text.trim_matches(' '))?).ok()?;
    let (user, password) = text.split_once(':')?;
    let user = if user.is_empty() { DEFAULT_USER } else { user };
    Some(Login {
        user: user.to_owned(),
        password: password.to_owned(),
    })
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count) = (0_u32, 0);
    let padding = text.len() - text.trim_end_matches('=').len();
    if padding > 2 || (padding > 0 && !text.len().is_multiple_of(4)) {
        return None;
    }
    for letter in text[..text.len() - padding].bytes() {
        let value = match letter {
            b'A'..=b'Z' => letter - b'A',
            b'a'..=b'z' => letter - b'a' + 26,
            b'0'..=b'9' => letter - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count).to_le_bytes()[0]);
            bits &= (1 << count) - 1;
        }
    }
    // What is left must be less than a letter, and empty.
    (count < 6 && bits == 0).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{decode_base64, parse_login};

    #[test]
    fn reads_logins() {
        for (header, expected) in [
            ("Basic ZGVmYXVsdDpzZWNyZXQ=", Some(("default", "secret"))),
            ("basic  OnNlY3JldA== ", Some(("default", "secret"))),
            ("Basic YWRhOmE6Yg==", Some(("ada", "a:b"))),
            ("Basic YWRhOmE6Yg", Some(("ada", "a:b"))),
            ("Basic c2VjcmV0", None),
            ("Basic", None),
            ("Basic YWRhOmE6Yg=", None),
            ("Bearer YWRhOmE6Yg==", None),
            ("Basic /w==", None),
        ] {
            let login = parse_login(header);
            let found = login.as_ref().map(|login| (&*login.user, &*login.password));
            assert_eq!(found, expected, "{header}");
        }
    }

    #[test]
    fn decodes_base64() {
        for (text, expected) in [
            ("", Some(&b""[..])),
            ("AP+/", Some(&[0, 255, 191])),
            ("Zg==", Some(b"f")),
            ("Zm8=", Some(b"fo")),
            ("Zm9v", Some(b"foo")),
            ("Z", None),
            ("Zh==", None),
            ("Zg=", None),
            ("Zg===", None),
            ("Zm9v====", None),
            ("Z-==", None),
        ] {
            assert_eq!(decode_base64(text).as_deref(), expected, "{text}");
        }
    }
}

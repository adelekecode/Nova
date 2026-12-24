//! The host that a request over HTTP is for.
//!
//! A web page can let the name of its own site stand for this machine, and then read answers as if they were its own. The
//! browser sends that name, so a server without a password only answers requests for hosts that can't be such a name.

use std::net::IpAddr;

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
    use super::is_fixed_host;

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

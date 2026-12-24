//! The `DOCTOR` command, which checks the connection.

use std::io::ErrorKind;

use nova_protocol::{Hello, NEWEST_PROTOCOL, OLDEST_PROTOCOL};

use crate::{
    connection::{Access, Client, SendError, connection_hint},
    output::{Format, OutputMode, colorize, format_response, printable},
};

/// How a witness answers `INFO`.
const WITNESS: &str = "ERR WITNESS ";

/// Returns whether a server answers, which the health check of the container relies on. It also does if it
/// needs a password that isn't known here, but not if the known one is wrong. A witness, which only votes for
/// automatic failover, is healthy if it answers as one.
pub async fn run_doctor(access: Access, output: OutputMode) -> bool {
    let address = access.address.clone();
    println!("Nova CLI doctor");
    println!("address {address}");

    match Client::connect(access, None).await {
        Ok(mut client) => {
            print_line(output, Status::Ok, "tcp connect", &address);
            run_doctor_on_connection(&mut client, output).await
        }
        Err(SendError::Connect { source, .. }) => {
            let detail = format!("{address} ({source})");
            print_line(output, Status::Fail, "tcp connect", &detail);
            // Otherwise, there is a server, but it isn't the right one, or doesn't encrypt anything.
            if source.kind() != ErrorKind::InvalidData {
                println!();
                println!("{}", connection_hint(&address));
            }
            false
        }
        Err(error) => {
            print_line(output, Status::Ok, "tcp connect", &address);
            print_line(output, Status::Fail, "login", &error.to_string());
            false
        }
    }
}

pub async fn run_doctor_on_connection(client: &mut Client, output: OutputMode) -> bool {
    let ping = match client.send("PING").await {
        Err(SendError::PasswordNeeded) => {
            let detail = SendError::PasswordNeeded.to_string();
            print_line(output, Status::Warn, "login", &detail);
            print_result(client, output);
            return true;
        }
        Err(error @ (SendError::WrongPassword { .. } | SendError::LoginFailed(_))) => {
            print_line(output, Status::Fail, "login", &error.to_string());
            return false;
        }
        ping => ping,
    };

    let login = match &client.access().login {
        Some(_) if client.needs_no_password() => {
            let detail = "the server has no password, although one was given".to_owned();
            Some((Status::Warn, detail))
        }
        Some(login) => Some((
            Status::Ok,
            format!("the password {} is right", login.origin()),
        )),
        None if ping.as_ref().is_ok_and(|answer| answer == "PONG") => {
            Some((Status::Ok, "the server has no password".to_owned()))
        }
        None => None,
    };
    if let Some((status, detail)) = login {
        print_line(output, status, "login", &detail);
    }

    if client.access().encryption.is_some() {
        print_line(
            output,
            Status::Ok,
            "encryption",
            "the connection is encrypted",
        );
    }

    let mut healthy = true;
    match ping {
        Ok(response) if response == "PONG" => print_line(output, Status::Ok, "PING", "PONG"),
        ping => {
            healthy = false;
            print_failure(output, "PING", ping);
        }
    }

    match client.hello().await {
        Ok(hello) => {
            let (status, detail) = compare_versions(hello.as_ref());
            healthy &= status != Status::Fail;
            print_line(output, status, "version", &detail);
        }
        Err(error) => {
            healthy = false;
            print_failure(output, "version", Err(error));
        }
    }

    match client.send("INFO").await {
        Ok(response) if response.starts_with("INFO ") => {
            print_line(output, Status::Ok, "INFO", "server metadata available");
            if output.format == Format::Raw {
                println!("{}", format_response(&response, output));
            } else {
                println!();
                println!("Server info:");
                for line in format_response(&response, output).lines() {
                    println!("  {line}");
                }
            }
        }
        // A witness has no data, so it refuses everything but PING, logging in, and what voting needs.
        Ok(response) if response.starts_with(WITNESS) => {
            let detail =
                "this server is a witness: it only votes for automatic failover, and has no data";
            print_line(output, Status::Ok, "role", detail);
        }
        info => {
            healthy = false;
            print_failure(output, "INFO", info);
        }
    }

    if healthy {
        print_result(client, output);
    }
    healthy
}

/// Says which versions this program and the server have, and whether one of them is too old for the other.
fn compare_versions(hello: Option<&Hello>) -> (Status, String) {
    const OWN: &str = env!("CARGO_PKG_VERSION");
    let Some(hello) = hello else {
        let detail = format!(
            "nova-cli has {OWN}. The server is older and can't say what it can do, so some commands may be unknown to it"
        );
        return (Status::Warn, detail);
    };
    let versions = format!("nova-cli has {OWN}, and the server has {}", hello.version);
    let (oldest, newest) = hello.protocols;
    if oldest > NEWEST_PROTOCOL {
        let detail = format!(
            "{versions}. nova-cli is too old for this server: it speaks version {NEWEST_PROTOCOL} of the protocol, and \
             the server {oldest} to {newest}"
        );
        return (Status::Fail, detail);
    }
    if newest < OLDEST_PROTOCOL {
        let detail = format!(
            "{versions}. The server is too old for this nova-cli: it speaks version {newest} of the protocol, and \
             nova-cli {OLDEST_PROTOCOL} to {NEWEST_PROTOCOL}"
        );
        return (Status::Fail, detail);
    }
    let shared = newest.min(NEWEST_PROTOCOL);
    let detail = format!("{versions}. Both speak version {shared} of the protocol");
    (Status::Ok, detail)
}

fn print_result(client: &Client, output: OutputMode) {
    println!();
    let detail = format!("Nova is reachable at {}", client.address());
    print_line(output, Status::Ok, "result", &detail);
}

fn print_failure(output: OutputMode, label: &str, result: Result<String, SendError>) {
    let detail = match result {
        Ok(response) => format!("unexpected response: {}", printable(&response, output)),
        Err(error) => format!("{:#}", anyhow::Error::from(error)),
    };
    print_line(output, Status::Fail, label, &detail);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

fn print_line(output: OutputMode, status: Status, label: &str, detail: &str) {
    let status = match status {
        Status::Ok => colorize(output.color, "32", "[ok]"),
        Status::Warn => colorize(output.color, "33", "[warn]"),
        Status::Fail => colorize(output.color, "31", "[fail]"),
    };
    println!("{status} {label:<12} {detail}");
}

#[cfg(test)]
mod tests {
    use super::{Format, Hello, OutputMode, Status, compare_versions, run_doctor_on_connection};
    use crate::connection::tests::{Answers, client_of, received};

    const OUTPUT: OutputMode = OutputMode {
        format: Format::Table,
        color: false,
        terminal: false,
        notes: false,
    };

    #[tokio::test]
    async fn a_witness_is_healthy() {
        const ANSWERS: Answers = &[
            "PONG\n",
            "HELLO server=nova version=0.1.0 protocol=1 protocols=1-1 features=replication\n",
            "ERR WITNESS this server is a witness: it only votes for automatic failover, and has no data\n",
        ];
        let (mut client, commands) = client_of(&[ANSWERS]).await;
        assert!(run_doctor_on_connection(&mut client, OUTPUT).await);
        assert_eq!(received(commands), ["PING", "HELLO", "INFO"]);
    }

    #[tokio::test]
    async fn another_refusal_of_info_is_not() {
        const ANSWERS: Answers = &[
            "PONG\n",
            "ERR UNKNOWN_COMMAND x\n",
            "ERR NOPERM this user can't read\n",
        ];
        let (mut client, commands) = client_of(&[ANSWERS]).await;
        assert!(!run_doctor_on_connection(&mut client, OUTPUT).await);
        assert_eq!(received(commands), ["PING", "HELLO", "INFO"]);
    }

    #[tokio::test]
    async fn a_server_from_before_hello_is_healthy() {
        const ANSWERS: Answers = &["PONG\n", "ERR UNKNOWN_COMMAND x\n", "INFO version=0.0.1\n"];
        let (mut client, commands) = client_of(&[ANSWERS]).await;
        assert!(run_doctor_on_connection(&mut client, OUTPUT).await);
        assert_eq!(received(commands), ["PING", "HELLO", "INFO"]);
    }

    #[test]
    fn says_which_side_is_too_old() {
        let compare = |protocols: &str| {
            let hello = format!(
                "HELLO server=nova version=9.0.0 protocol=1 protocols={protocols} features=batch"
            );
            compare_versions(Hello::parse(&hello).as_ref())
        };
        let own = env!("CARGO_PKG_VERSION");
        let both = format!("nova-cli has {own}, and the server has 9.0.0. ");
        let same = format!("{both}Both speak version 1 of the protocol");
        assert_eq!(compare("1-1"), (Status::Ok, same.clone()));
        assert_eq!(compare("1-3"), (Status::Ok, same));
        let (status, detail) = compare("2-3");
        assert_eq!(status, Status::Fail);
        assert!(
            detail.contains("nova-cli is too old for this server"),
            "{detail}"
        );
        let (status, detail) = compare("0-0");
        assert_eq!(status, Status::Fail);
        assert!(detail.contains("The server is too old"), "{detail}");
        assert_eq!(compare_versions(None).0, Status::Warn);
    }
}

//! The `DOCTOR` command, which checks the connection.

use std::io::ErrorKind;

use crate::{
    connection::{Access, Client, SendError, connection_hint},
    output::{Format, OutputMode, colorize, format_response, printable},
};

/// Returns whether a server answers, which the health check of the container relies on. It also does if it
/// needs a password that isn't known here, but not if the known one is wrong.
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

#[derive(Clone, Copy)]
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

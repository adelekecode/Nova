//! The `DOCTOR` command, which checks the connection.

use crate::{
    connection::{ClientConnection, connection_hint},
    output::{OutputMode, colorize, format_response},
};

pub async fn run_doctor(address: &str, output: OutputMode) -> anyhow::Result<bool> {
    println!("Nova CLI doctor");
    println!("address {address}");

    match ClientConnection::connect(address).await {
        Ok(mut connection) => {
            print_doctor_line(output, true, "tcp connect", address);
            run_doctor_on_connection(&mut connection, address, output).await
        }
        Err(error) => {
            print_doctor_line(
                output,
                false,
                "tcp connect",
                &format!("{address} ({})", error.root_cause()),
            );
            println!();
            println!("{}", connection_hint(address));
            Ok(false)
        }
    }
}

pub async fn run_doctor_on_connection(
    connection: &mut ClientConnection,
    address: &str,
    output: OutputMode,
) -> anyhow::Result<bool> {
    let mut healthy = true;

    match connection.send("PING").await {
        Ok(response) if response == "PONG" => {
            print_doctor_line(output, true, "PING", "PONG");
        }
        Ok(response) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "PING",
                &format!("unexpected response: {response}"),
            );
        }
        Err(error) => {
            healthy = false;
            print_doctor_line(output, false, "PING", &error.to_string());
        }
    }

    match connection.send("INFO").await {
        Ok(response) if response.starts_with("INFO ") => {
            print_doctor_line(output, true, "INFO", "server metadata available");
            if output.raw {
                println!("{response}");
            } else {
                println!();
                println!("Server info:");
                for line in format_response(&response, output).lines() {
                    println!("  {line}");
                }
            }
        }
        Ok(response) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "INFO",
                &format!("unexpected response: {response}"),
            );
        }
        Err(error) => {
            healthy = false;
            print_doctor_line(output, false, "INFO", &error.to_string());
        }
    }

    if healthy {
        println!();
        print_doctor_line(
            output,
            true,
            "result",
            &format!("Nova is reachable at {address}"),
        );
    }

    Ok(healthy)
}

fn print_doctor_line(output: OutputMode, ok: bool, label: &str, detail: &str) {
    let status = if ok {
        colorize(output.color, "32", "[ok]")
    } else {
        colorize(output.color, "31", "[fail]")
    };
    println!("{status} {label:<12} {detail}");
}

//! The `DOCTOR` command, which checks the connection.

use crate::{
    connection::{Client, connection_hint},
    output::{Format, OutputMode, colorize, format_response, printable},
};

pub async fn run_doctor(address: &str, output: OutputMode) -> bool {
    println!("Nova CLI doctor");
    println!("address {address}");

    match Client::connect(address).await {
        Ok(mut client) => {
            print_doctor_line(output, true, "tcp connect", address);
            run_doctor_on_connection(&mut client, output).await
        }
        Err(error) => {
            print_doctor_line(
                output,
                false,
                "tcp connect",
                &format!("{address} ({error})"),
            );
            println!();
            println!("{}", connection_hint(address));
            false
        }
    }
}

pub async fn run_doctor_on_connection(client: &mut Client, output: OutputMode) -> bool {
    let mut healthy = true;

    match client.send("PING").await {
        Ok(response) if response == "PONG" => {
            print_doctor_line(output, true, "PING", "PONG");
        }
        Ok(response) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "PING",
                &format!("unexpected response: {}", printable(&response, output)),
            );
        }
        Err(error) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "PING",
                &format!("{:#}", anyhow::Error::from(error)),
            );
        }
    }

    match client.send("INFO").await {
        Ok(response) if response.starts_with("INFO ") => {
            print_doctor_line(output, true, "INFO", "server metadata available");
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
        Ok(response) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "INFO",
                &format!("unexpected response: {}", printable(&response, output)),
            );
        }
        Err(error) => {
            healthy = false;
            print_doctor_line(
                output,
                false,
                "INFO",
                &format!("{:#}", anyhow::Error::from(error)),
            );
        }
    }

    if healthy {
        println!();
        print_doctor_line(
            output,
            true,
            "result",
            &format!("Nova is reachable at {}", client.address()),
        );
    }

    healthy
}

fn print_doctor_line(output: OutputMode, ok: bool, label: &str, detail: &str) {
    let status = if ok {
        colorize(output.color, "32", "[ok]")
    } else {
        colorize(output.color, "31", "[fail]")
    };
    println!("{status} {label:<12} {detail}");
}

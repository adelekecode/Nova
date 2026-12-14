//! Command-line client for Nova.

mod arguments;
mod commands;
mod connection;
mod data;
mod doctor;
mod editor;
mod output;
mod session;
mod syntax;
mod times;
mod transfer;

use std::{
    io::{self, IsTerminal},
    process::ExitCode,
};

use anyhow::Context;
use clap::Parser;

use crate::{
    arguments::Arguments,
    commands::{LocalCommand, parse_one_shot_local_command, run_local_command},
    connection::{Client, connection_hint},
    doctor::run_doctor,
    output::OutputMode,
    session::{Outcome, history_path, run_command, run_repl, run_stdin_commands},
    times::now,
    transfer::Transfer,
};

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let arguments = Arguments::parse();
    let _ = arguments.help;
    let address = arguments.server_address();
    let terminal = io::stdout().is_terminal();
    let output = OutputMode {
        format: arguments.format(),
        color: terminal && !arguments.no_color,
        terminal,
    };

    if let Some(local) = parse_one_shot_local_command(&arguments.command) {
        if local == LocalCommand::Doctor {
            let healthy = run_doctor(&address, output).await;
            return Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        run_local_command(local, output)?;
        return Ok(ExitCode::SUCCESS);
    }

    let mut client = Client::connect(&address)
        .await
        .with_context(|| connection_hint(&address))?;
    let outcome = if arguments.command.is_empty() {
        if io::stdin().is_terminal() {
            run_repl(
                &mut client,
                output,
                history_path(arguments.no_history, arguments.history_file),
            )
            .await
        } else {
            run_stdin_commands(&mut client, output).await
        }
    } else {
        let words: Vec<&str> = arguments.command.iter().map(String::as_str).collect();
        // These words can contain spaces, unlike those of commands that are typed here.
        if let Some(transfer) = Transfer::parse(&words, now()) {
            transfer?.run(&mut client, output).await?;
            Ok(Outcome::Done)
        } else {
            run_command(&mut client, &words.join(" "), output).await
        }
    }?;
    Ok(match outcome {
        Outcome::Refused => ExitCode::FAILURE,
        Outcome::Done | Outcome::Quit => ExitCode::SUCCESS,
    })
}

//! Command-line client for Nova.

mod arguments;
mod commands;
mod connection;
mod doctor;
mod editor;
mod output;
mod session;
mod syntax;

use std::io::{self, IsTerminal};

use anyhow::Context;
use clap::Parser;

use crate::{
    arguments::Arguments,
    commands::{LocalCommand, parse_one_shot_local_command, run_local_command},
    connection::{Client, connection_hint},
    doctor::run_doctor,
    output::{OutputMode, print_response},
    session::{history_path, run_repl, run_stdin_commands},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arguments = Arguments::parse();
    let _ = arguments.help;
    let address = arguments.server_address();
    let terminal = io::stdout().is_terminal();
    let output = OutputMode {
        color: terminal && !arguments.no_color,
        raw: arguments.raw,
        terminal,
    };

    if let Some(local) = parse_one_shot_local_command(&arguments.command) {
        if local == LocalCommand::Doctor {
            let healthy = run_doctor(&address, output).await;
            if !healthy {
                std::process::exit(1);
            }
            return Ok(());
        }
        run_local_command(local, output)?;
        return Ok(());
    }

    let mut client = Client::connect(&address)
        .await
        .with_context(|| connection_hint(&address))?;
    if arguments.command.is_empty() {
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
        let command = arguments.command.join(" ");
        let response = client.send(&command).await?;
        print_response(&response, output);
        Ok(())
    }
}

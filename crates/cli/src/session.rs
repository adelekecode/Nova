//! Reading commands from a terminal or from a pipe.

use std::{env, io, path::PathBuf};

use anyhow::Context;
use rustyline::{DefaultEditor, error::ReadlineError};

use crate::{
    commands::{LocalCommand, parse_local_command, run_local_command},
    connection::ClientConnection,
    doctor::run_doctor_on_connection,
    output::{OutputMode, print_response},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub async fn run_repl(
    connection: &mut ClientConnection,
    address: &str,
    output: OutputMode,
    history_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut editor = DefaultEditor::new().context("failed to initialize line editor")?;
    load_history(&mut editor, history_path.as_ref());

    println!("Nova CLI {VERSION} - connected to {address}");
    println!("Type HELP for commands, or QUIT to exit.");

    loop {
        match editor.readline("nova> ") {
            Ok(input) => {
                let input = input.trim();
                if input.is_empty() {
                    continue;
                }

                if !input.starts_with('.') {
                    let _ = editor.add_history_entry(input);
                }

                if let Some(local) = parse_local_command(input) {
                    if local == LocalCommand::Quit {
                        save_history(&mut editor, history_path.as_ref());
                        return Ok(());
                    }
                    if local == LocalCommand::Doctor {
                        run_doctor_on_connection(connection, address, output).await?;
                    } else {
                        run_local_command(local, output)?;
                    }
                    continue;
                }

                let response = connection.send(input).await?;
                print_response(&response, output);
            }
            Err(ReadlineError::Interrupted) => {
                println!("Use QUIT to exit.");
            }
            Err(ReadlineError::Eof) => {
                println!();
                save_history(&mut editor, history_path.as_ref());
                return Ok(());
            }
            Err(error) => return Err(error).context("failed to read interactive input"),
        }
    }
}

pub async fn run_stdin_commands(
    connection: &mut ClientConnection,
    address: &str,
    output: OutputMode,
) -> anyhow::Result<()> {
    let mut input = String::new();
    while io::stdin().read_line(&mut input)? > 0 {
        let command = input.trim();
        if !command.is_empty() {
            if let Some(local) = parse_local_command(command) {
                if local == LocalCommand::Quit {
                    return Ok(());
                }
                if local == LocalCommand::Doctor {
                    run_doctor_on_connection(connection, address, output).await?;
                } else {
                    run_local_command(local, output)?;
                }
            } else {
                let response = connection.send(command).await?;
                print_response(&response, output);
            }
        }
        input.clear();
    }
    Ok(())
}

pub fn history_path(no_history: bool, explicit_path: Option<PathBuf>) -> Option<PathBuf> {
    if no_history {
        return None;
    }
    explicit_path.or_else(default_history_path)
}

fn default_history_path() -> Option<PathBuf> {
    env::var_os("HOME").map(|home| PathBuf::from(home).join(".nova-cli-history"))
}

fn load_history(editor: &mut DefaultEditor, path: Option<&PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if path.exists() {
        let _ = editor.load_history(path);
    }
}

fn save_history(editor: &mut DefaultEditor, path: Option<&PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = editor.save_history(path);
}

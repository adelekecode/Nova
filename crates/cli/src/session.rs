//! Reading commands from a terminal or from a pipe.

use std::{env, io, ops::ControlFlow, path::PathBuf};

use anyhow::{Context, anyhow};
use rustyline::{CompletionType, Config, Editor, error::ReadlineError, history::DefaultHistory};
use tokio::signal::ctrl_c;

use crate::{
    commands::{LocalCommand, parse_local_command, run_local_command},
    connection::Client,
    doctor::run_doctor_on_connection,
    editor::CommandHelper,
    output::{OutputMode, colorize, print_response},
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

type LineEditor = Editor<CommandHelper, DefaultHistory>;

/// Reads commands from a terminal until the user ends the session.
///
/// Losing the connection doesn't end it, and the next command connects again.
pub async fn run_repl(
    client: &mut Client,
    output: OutputMode,
    history_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let mut editor = line_editor(output)?;
    load_history(&mut editor, history_path.as_ref());

    println!("Nova CLI {VERSION} - connected to {}", client.address());
    println!("Type HELP for commands, or QUIT to exit. The Tab key completes commands.");

    loop {
        let prompt = if client.is_connected() {
            "nova> "
        } else {
            "not connected> "
        };
        match editor.readline(prompt) {
            Ok(input) => {
                for command in commands(&input) {
                    if !command.starts_with('.') {
                        let _ = editor.add_history_entry(command);
                    }
                }
                // The process can be ended while a command runs, so there may be no later moment.
                save_history(&mut editor, history_path.as_ref());
                let result = tokio::select! {
                    result = run_lines(client, &input, output) => result,
                    _ = ctrl_c() => Err(anyhow!(
                        "stopped. A command that was running may have been carried out or not"
                    )),
                };
                match result {
                    Ok(ControlFlow::Continue(())) => {}
                    Ok(ControlFlow::Break(())) => return Ok(()),
                    Err(error) => {
                        println!("{}", colorize(output.color, "31", &format!("{error:#}")));
                    }
                }
            }
            Err(ReadlineError::Interrupted) => {
                println!("Use QUIT to exit.");
            }
            // Ctrl-C while a command was running also arrives here, after the command was stopped.
            Err(ReadlineError::Signal(_)) => {}
            Err(ReadlineError::Eof) => {
                println!();
                return Ok(());
            }
            Err(error) => return Err(error).context("failed to read interactive input"),
        }
    }
}

/// Runs commands from a pipe or a file, and stops at the first without an answer.
pub async fn run_stdin_commands(client: &mut Client, output: OutputMode) -> anyhow::Result<()> {
    for (index, line) in io::stdin().lines().enumerate() {
        for command in commands(&line?) {
            let flow = run_command(client, command, output)
                .await
                .with_context(|| format!("stopped at line {} of the input", index + 1))?;
            if flow.is_break() {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Runs what was typed, or several lines that were pasted at once. Stops at the first command without
/// an answer, because the others may depend on it.
async fn run_lines(
    client: &mut Client,
    input: &str,
    output: OutputMode,
) -> anyhow::Result<ControlFlow<()>> {
    let mut commands = commands(input);
    while let Some(command) = commands.next() {
        let result = run_command(client, command, output).await;
        let left = commands.clone().count();
        let flow = if result.is_err() && left > 0 {
            result.with_context(|| format!("stopped at {command}, with {left} more not run"))?
        } else {
            result?
        };
        if flow.is_break() {
            return Ok(flow);
        }
    }
    Ok(ControlFlow::Continue(()))
}

/// Returns the lines that aren't empty.
fn commands(input: &str) -> impl Iterator<Item = &str> + Clone {
    input.lines().map(str::trim).filter(|line| !line.is_empty())
}

/// Runs one command and prints the result. Breaks if it ends the session.
async fn run_command(
    client: &mut Client,
    command: &str,
    output: OutputMode,
) -> anyhow::Result<ControlFlow<()>> {
    match parse_local_command(command) {
        Some(LocalCommand::Quit) => return Ok(ControlFlow::Break(())),
        Some(LocalCommand::Doctor) => {
            run_doctor_on_connection(client, output).await;
        }
        Some(local) => run_local_command(local, output)?,
        None => print_response(&client.send(command).await?, output),
    }
    Ok(ControlFlow::Continue(()))
}

fn line_editor(output: OutputMode) -> anyhow::Result<LineEditor> {
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .build();
    let mut editor = Editor::with_config(config).context("failed to initialize line editor")?;
    editor.set_helper(Some(CommandHelper {
        hints: output.color,
    }));
    Ok(editor)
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

fn load_history(editor: &mut LineEditor, path: Option<&PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if path.exists() {
        let _ = editor.load_history(path);
    }
}

/// Adds the new commands to the file, and keeps what other sessions added in the meantime.
fn save_history(editor: &mut LineEditor, path: Option<&PathBuf>) {
    let Some(path) = path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = editor.append_history(path);
}

#[cfg(test)]
mod tests {
    use super::{ControlFlow, OutputMode, run_lines};
    use crate::connection::tests::{Answers, client_of, received};

    const OUTPUT: OutputMode = OutputMode {
        color: false,
        raw: true,
        terminal: false,
    };

    #[tokio::test]
    async fn pasted_lines_stop_at_the_first_without_an_answer() {
        // The connection is lost during the second command. There would be a new one for the third.
        const CONNECTIONS: &[Answers] = &[&["ERR A refused\n", ""], &["OK\n"]];
        let (mut client, commands) = client_of(CONNECTIONS).await;
        let error = run_lines(
            &mut client,
            "WRITE a 1 1\n\nWRITE a 2 2\nWRITE a 3 3\n",
            OUTPUT,
        )
        .await
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains("stopped at WRITE a 2 2, with 1 more not run"),
            "{error}"
        );
        assert!(error.contains("may have been carried out"), "{error}");
        assert_eq!(received(commands), ["WRITE a 1 1", "WRITE a 2 2"]);
    }

    #[tokio::test]
    async fn pasted_lines_stop_at_quit() {
        let (mut client, commands) = client_of(&[&["PONG\n"]]).await;
        let flow = run_lines(&mut client, "PING\nQUIT\nPING", OUTPUT).await;
        assert_eq!(flow.unwrap(), ControlFlow::Break(()));
        assert_eq!(received(commands), ["PING"]);
    }
}

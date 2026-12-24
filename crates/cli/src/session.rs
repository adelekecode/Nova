//! Reading commands from a terminal or from a pipe.

use std::{env, io, path::PathBuf};

use anyhow::{Context, anyhow, bail, ensure};
use nova_protocol::parse_backup;
use rustyline::{CompletionType, Config, Editor, error::ReadlineError, history::DefaultHistory};
use tokio::signal::ctrl_c;

use crate::{
    commands::{LocalCommand, parse_local_command, run_local_command},
    connection::Client,
    doctor::run_doctor_on_connection,
    editor::CommandHelper,
    login::{Login, auth_arguments, is_secret},
    names::Names,
    notes::{find_note, note_about_missing_feature, note_about_quotes, note_about_refusal},
    output::{OutputMode, colorize, is_refused, print_note, print_response},
    syntax::{Beginning, split},
    times::{check_deletion, now, resolve},
    transfer::Transfer,
    view::View,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How a command ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Done,
    /// A backup was made and has damaged blocks, or the database is damaged.
    Damaged,
    /// The server answered with an error.
    Refused,
    /// The user wants to end the session.
    Quit,
}

type LineEditor = Editor<CommandHelper, DefaultHistory>;

/// Reads commands from a terminal until the user ends the session.
///
/// Losing the connection doesn't end it, and the next command connects again.
pub async fn run_repl(
    client: &mut Client,
    output: OutputMode,
    history_path: Option<PathBuf>,
) -> anyhow::Result<Outcome> {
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
        if let Some(helper) = editor.helper_mut() {
            let access = client.is_connected().then(|| client.access().clone());
            helper.names.start_command(access);
        }
        match editor.readline(prompt) {
            Ok(input) => {
                for command in commands(&input) {
                    if !command.starts_with('.') && !is_secret(command) {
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
                    Ok(Outcome::Done | Outcome::Damaged | Outcome::Refused) => {}
                    Ok(Outcome::Quit) => return Ok(Outcome::Quit),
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
                return Ok(Outcome::Quit);
            }
            Err(error) => return Err(error).context("failed to read interactive input"),
        }
    }
}

/// Runs commands from a pipe or a file, and stops at the first without an answer. The outcome says
/// whether any command was refused, or else whether something is damaged that was backed up.
pub async fn run_stdin_commands(
    client: &mut Client,
    output: OutputMode,
) -> anyhow::Result<Outcome> {
    let mut outcome = Outcome::Done;
    for (index, line) in io::stdin().lines().enumerate() {
        for command in commands(&line?) {
            let result = run_command(client, command, output)
                .await
                .with_context(|| format!("stopped at line {} of the input", index + 1))?;
            match result {
                Outcome::Damaged if outcome == Outcome::Done => outcome = Outcome::Damaged,
                Outcome::Done | Outcome::Damaged => {}
                Outcome::Refused => outcome = Outcome::Refused,
                Outcome::Quit => return Ok(outcome),
            }
        }
    }
    Ok(outcome)
}

/// Runs what was typed, or several lines that were pasted at once. Stops at the first command without
/// an answer, because the others may depend on it.
async fn run_lines(
    client: &mut Client,
    input: &str,
    output: OutputMode,
) -> anyhow::Result<Outcome> {
    let mut commands = commands(input);
    while let Some(command) = commands.next() {
        let result = run_command(client, command, output).await;
        let left = commands.clone().count();
        let outcome = if result.is_err() && left > 0 {
            let shown = if is_secret(command) { "AUTH" } else { command };
            result.with_context(|| format!("stopped at {shown}, with {left} more not run"))?
        } else {
            result?
        };
        if outcome == Outcome::Quit {
            return Ok(outcome);
        }
    }
    Ok(Outcome::Done)
}

/// Returns the lines that aren't empty.
fn commands(input: &str) -> impl Iterator<Item = &str> + Clone {
    input.lines().map(str::trim).filter(|line| !line.is_empty())
}

/// Runs one command and prints the result.
pub async fn run_command(
    client: &mut Client,
    command: &str,
    output: OutputMode,
) -> anyhow::Result<Outcome> {
    if let Some(arguments) = auth_arguments(command) {
        return authenticate(client, &arguments, output).await;
    }
    match parse_local_command(command) {
        Some(LocalCommand::Quit) => return Ok(Outcome::Quit),
        Some(LocalCommand::Doctor) => {
            run_doctor_on_connection(client, output).await;
        }
        Some(local) => run_local_command(local, output)?,
        None => {
            if let Some(transfer) = parse_transfer(command) {
                transfer?.run(client, output).await?;
                return Ok(Outcome::Done);
            }
            if let Some(view) = View::parse(&words_of(command), now()) {
                view?.run(client, output).await?;
                return Ok(Outcome::Done);
            }
            check_deletion(command)?;
            return Ok(send_command(client, command, output).await?.0);
        }
    }
    Ok(Outcome::Done)
}

/// Runs the command that was given as arguments of the program.
pub async fn run_arguments(
    client: &mut Client,
    words: &[String],
    output: OutputMode,
) -> anyhow::Result<Outcome> {
    let (outcome, answer) = send_command(client, &words.join(" "), output).await?;
    if output.notes
        && let Some(note) = note_about_quotes(words, &answer)
    {
        print_note(note, output);
    }
    Ok(outcome)
}

/// Sends a command and prints the answer, which is also returned.
async fn send_command(
    client: &mut Client,
    command: &str,
    output: OutputMode,
) -> anyhow::Result<(Outcome, String)> {
    let command = resolve(command, now());
    let answer = client.send(&command).await?;
    print_response(&answer, output);
    if is_refused(&answer) {
        if output.notes
            && let Some(note) = note_about_refusal(&answer)
        {
            print_note(note, output);
        }
        if output.notes
            && let Some(note) = note_about_missing_feature(client, &command, &answer).await
        {
            print_note(&note, output);
        }
        return Ok((Outcome::Refused, answer));
    }
    if let Some(warning) = warning_about_backup(&answer) {
        // Where it can't be taken for a part of the answer, and where `cron` sends it by mail.
        eprintln!("{}", colorize(output.color, "31", &warning));
        return Ok((Outcome::Damaged, answer));
    }
    if output.notes
        && let Some(note) = find_note(client, &command, &answer).await
    {
        print_note(&note, output);
    }
    Ok((Outcome::Done, answer))
}

/// Returns what a person has to know about a backup that was just made, if something is damaged.
fn warning_about_backup(answer: &str) -> Option<String> {
    let backup = parse_backup(answer).ok()?;
    let mut warnings = Vec::new();
    if backup.damaged_blocks > 0 {
        let blocks = if backup.damaged_blocks == 1 {
            "1 damaged block is"
        } else {
            &format!("{} damaged blocks are", backup.damaged_blocks)
        };
        warnings.push(format!(
            "WARNING: {blocks} in this backup as well. Keep your older backups: they may have the data intact. Don't \
             let a script delete them before you have checked. `nova-server repair` shows what is affected, once the \
             server is stopped."
        ));
    }
    if backup.unusable_segments > 0 {
        let segments = if backup.unusable_segments == 1 {
            "1 segment"
        } else {
            &format!("{} segments", backup.unusable_segments)
        };
        warnings.push(format!(
            "WARNING: the points in {segments} of the database can't be read anymore once the server stops, because \
             the disk damaged their indexes. This backup has them. Check it with `nova-server check-backup` before \
             you stop the server, and then restore it."
        ));
    }
    if backup.left_out_segments > 0 {
        let segments = if backup.left_out_segments == 1 {
            "1 segment"
        } else {
            &format!("{} segments", backup.left_out_segments)
        };
        warnings.push(format!(
            "WARNING: this backup lacks the points of {segments} of the database, which the server couldn't read. \
             Keep your older backups: they may have them. Don't let a script delete them before you have checked. \
             `nova-server check-backup` shows how many notes it has about them."
        ));
    }
    (!warnings.is_empty()).then(|| warnings.join("\n"))
}

/// Logs in with the password that was given, or asks for it. The client has to know it for its next
/// connections, so the command isn't just passed on.
async fn authenticate(
    client: &mut Client,
    arguments: &[&str],
    output: OutputMode,
) -> anyhow::Result<Outcome> {
    let login = match arguments {
        [] => None,
        [password] => Some(Login::typed(None, password)),
        [user, password] => Some(Login::typed(Some(user), password)),
        _ => bail!("usage: AUTH [[<user>] <password>]. Without a password, it asks for one"),
    };
    let needs_password = match login {
        None => client.ask().await?,
        Some(login) => {
            client
                .log_in_with(login.map_err(anyhow::Error::msg)?)
                .await?
        }
    };
    let response = if needs_password {
        "OK"
    } else {
        "ERR NO_PASSWORD_SET the server has no password"
    };
    print_response(response, output);
    Ok(if needs_password {
        Outcome::Done
    } else {
        Outcome::Refused
    })
}

/// Splits a command like the server does.
fn words_of(command: &str) -> Vec<&str> {
    let Beginning {
        mut words, current, ..
    } = split(command);
    words.push(current);
    words
}

fn parse_transfer(command: &str) -> Option<anyhow::Result<Transfer>> {
    let transfer = Transfer::parse(&words_of(command), now())?;
    Some(transfer.and_then(|transfer| {
        ensure!(
            !transfer.reads_standard_input(),
            "the commands come from the standard input themselves, so import a file"
        );
        Ok(transfer)
    }))
}

fn line_editor(output: OutputMode) -> anyhow::Result<LineEditor> {
    let config = Config::builder()
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .build();
    let mut editor = Editor::with_config(config).context("failed to initialize line editor")?;
    editor.set_helper(Some(CommandHelper {
        hints: output.color,
        names: Names::new(),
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
    use super::{Outcome, OutputMode, run_command, run_lines, warning_about_backup};
    use crate::connection::tests::{Answers, client_of, received};

    #[tokio::test]
    async fn pasted_lines_stop_at_the_first_without_an_answer() {
        // The connection is lost during the second command. There would be a new one for the third.
        const CONNECTIONS: &[Answers] = &[&["ERR A refused\n", ""], &["OK\n"]];
        let (mut client, commands) = client_of(CONNECTIONS).await;
        let error = run_lines(
            &mut client,
            "WRITE a 1 1\n\nWRITE a 2 2\nWRITE a 3 3\n",
            OutputMode::default(),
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
    async fn damage_in_a_backup_is_told_apart_from_failure() {
        let (mut client, _commands) = client_of(&[&[
            "BACKUP a 1 2 0 0\n",
            "BACKUP a 1 2 3 0\n",
            "BACKUP a 1 2 0 1\n",
            "BACKUP a 1 2 0 0 2\n",
            "ERR BACKUP_EXISTS there is one\n",
            "",
        ]])
        .await;
        for expected in [
            Outcome::Done,
            Outcome::Damaged,
            Outcome::Damaged,
            Outcome::Damaged,
            Outcome::Refused,
        ] {
            let outcome = run_command(&mut client, "BACKUP START a", OutputMode::default()).await;
            assert_eq!(outcome.unwrap(), expected);
        }
        let lost = run_command(&mut client, "BACKUP START", OutputMode::default()).await;
        let error = lost.unwrap_err().to_string();
        assert!(error.contains("it goes on"), "{error}");

        assert_eq!(warning_about_backup("BACKUP a 1 2 0 0"), None);
        assert_eq!(warning_about_backup("OK"), None);
        let both = warning_about_backup("BACKUP a 1 2 1 1").unwrap();
        for expected in ["1 damaged block is", "older backups", "check-backup"] {
            assert!(both.contains(expected), "{both}");
        }
        // A server before the last field sends five words.
        assert_eq!(warning_about_backup("BACKUP a 1 2 0 0 0"), None);
        let lacks = warning_about_backup("BACKUP a 1 2 0 0 2").unwrap();
        for expected in [
            "lacks the points of 2 segments",
            "couldn't read",
            "Keep your older backups",
        ] {
            assert!(lacks.contains(expected), "{lacks}");
        }
    }

    #[tokio::test]
    async fn pasted_lines_stop_at_quit() {
        let (mut client, commands) = client_of(&[&["PONG\n"]]).await;
        let flow = run_lines(&mut client, "PING\nQUIT\nPING", OutputMode::default()).await;
        assert_eq!(flow.unwrap(), Outcome::Quit);
        assert_eq!(received(commands), ["PING"]);
    }
}

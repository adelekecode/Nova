//! Command-line client for Nova.

mod arguments;
mod commands;
mod connection;
mod data;
mod doctor;
mod editor;
mod ending;
mod login;
mod names;
mod notes;
mod output;
mod session;
mod syntax;
mod times;
mod transfer;
mod view;

use std::{
    env,
    io::{self, IsTerminal},
    path::Path,
    process::ExitCode,
};

#[cfg(feature = "tls")]
use anyhow::Context as _;
use anyhow::ensure;
use clap::{CommandFactory, Parser, error::ErrorKind};

use crate::{
    arguments::Arguments,
    commands::{LocalCommand, parse_one_shot_local_command, run_local_command},
    connection::{Access, Ask, Client, Encryption, SendError, explain, explain_any},
    doctor::run_doctor,
    login::{Login, PASSWORD_VARIABLE, ask, auth_arguments},
    output::{Format, OutputMode},
    session::{Outcome, history_path, run_arguments, run_repl, run_stdin_commands},
    times::now,
    transfer::Transfer,
    view::View,
};

#[tokio::main]
async fn main() -> anyhow::Result<ExitCode> {
    let arguments = Arguments::parse();
    let _ = arguments.help;
    if let Some(mistake) = arguments.mistake() {
        let error = Arguments::command().error(ErrorKind::UnknownArgument, mistake);
        error.exit();
    }
    // Before the password is asked for, or anything else changes the terminal. Without signals, nova-cli still works.
    let _ = ending::put_back_on_signals();
    let terminal = io::stdout().is_terminal();
    // Commands from a pipe can't wait for a person.
    let has_person = io::stdin().is_terminal();
    let output = OutputMode {
        format: arguments.format(),
        color: terminal && !arguments.no_color,
        terminal,
        notes: terminal && has_person && arguments.format() == Format::Table,
    };

    // The words can also be one argument.
    let is_login = auth_arguments(&arguments.command.join(" ")).is_some();
    ensure!(
        !is_login,
        "AUTH only works in an interactive session. Other users can see the command line, your shell \
         keeps it in its history, and the login would end with this command. Put the password into a file \
         and give its name with --password-file or NOVA_PASSWORD_FILE, or set {PASSWORD_VARIABLE}"
    );

    let local = parse_one_shot_local_command(&arguments.command);
    if let Some(local) = local {
        if local == LocalCommand::Doctor {
            let access = access(&arguments)?;
            let healthy = run_doctor(access, output).await;
            return Ok(if healthy {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        run_local_command(local, output)?;
        return Ok(ExitCode::SUCCESS);
    }

    let mut client = Client::connect(access(&arguments)?, has_person.then_some(ask as Ask))
        .await
        .map_err(explain)?;
    if client.needs_no_password() {
        eprintln!("Warning: the server has no password, although one was given");
    }
    let outcome = if arguments.command.is_empty() {
        if has_person {
            // Asks for the password before the first command is typed. Other problems come up with that.
            if let Err(
                error @ (SendError::PasswordNeeded
                | SendError::WrongPassword { .. }
                | SendError::InvalidPassword(_)
                | SendError::LoginFailed(_)
                | SendError::Question(_)),
            ) = client.log_in().await
            {
                return Err(error.into());
            }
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
        } else if let Some(view) = View::parse(&words, now()) {
            view?.run(&mut client, output).await?;
            Ok(Outcome::Done)
        } else {
            run_arguments(&mut client, &arguments.command, output).await
        }
    }
    .map_err(explain_any)?;
    Ok(match outcome {
        // Not 2, which also stands for a mistake in the command line. Nobody should take that for a backup.
        Outcome::Damaged => ExitCode::from(3),
        Outcome::Refused => ExitCode::FAILURE,
        Outcome::Done | Outcome::Quit => ExitCode::SUCCESS,
    })
}

/// Only read when there is something to connect to, so that `HELP` works with a wrong setting too.
fn access(arguments: &Arguments) -> anyhow::Result<Access> {
    Ok(Access {
        address: arguments.server_address(),
        user: arguments.user.clone(),
        login: Login::find(
            arguments.user.as_deref(),
            arguments.password_file.as_deref(),
            env::var(PASSWORD_VARIABLE),
        )?,
        encryption: match &arguments.tls_ca {
            Some(file) => Some(read_certificates(file)?),
            None if arguments.tls => Some(trust_system()?),
            None => None,
        },
    })
}

#[cfg(feature = "tls")]
fn read_certificates(file: &Path) -> anyhow::Result<Encryption> {
    Encryption::trusting(file)
        .with_context(|| format!("--tls-ca can't be used: {}", file.display()))
}

#[cfg(feature = "tls")]
fn trust_system() -> anyhow::Result<Encryption> {
    Encryption::trusting_system().context("--tls can't be used, but --tls-ca can")
}

#[cfg(not(feature = "tls"))]
fn read_certificates(_file: &Path) -> anyhow::Result<Encryption> {
    anyhow::bail!("--tls-ca can't be used: this program was built without encryption")
}

#[cfg(not(feature = "tls"))]
fn trust_system() -> anyhow::Result<Encryption> {
    anyhow::bail!("--tls can't be used: this program was built without encryption")
}

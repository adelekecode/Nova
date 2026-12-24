//! Commands that the client handles itself, and its help.

use std::io::{self, Write};

use crate::output::OutputMode;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalCommand {
    Help,
    Clear,
    Quit,
    Doctor,
}

pub fn parse_one_shot_local_command(command: &[String]) -> Option<LocalCommand> {
    if command.len() == 1 {
        parse_local_command(&command[0])
    } else {
        None
    }
}

pub fn parse_local_command(input: &str) -> Option<LocalCommand> {
    match input.trim().to_ascii_lowercase().as_str() {
        "help" | "?" | ".help" => Some(LocalCommand::Help),
        "clear" | ".clear" => Some(LocalCommand::Clear),
        "quit" | "exit" | "q" | ".quit" | ".exit" => Some(LocalCommand::Quit),
        "doctor" | ".doctor" => Some(LocalCommand::Doctor),
        _ => None,
    }
}

pub fn run_local_command(command: LocalCommand, output: OutputMode) -> anyhow::Result<()> {
    match command {
        LocalCommand::Help => {
            println!("{}", command_help());
        }
        LocalCommand::Clear => {
            if output.terminal {
                print!("\x1b[2J\x1b[H");
                io::stdout().flush()?;
            }
        }
        LocalCommand::Quit | LocalCommand::Doctor => {}
    }
    Ok(())
}

fn command_help() -> &'static str {
    "Nova CLI commands

Server commands:
  PING
  WRITE <series> <time> <value>
  BATCH <series> <time> <value> [<series> <time> <value> ...]
  RANGE <series> <start> <end>
  QUERY <selector> <start> <end> [<operation>]
  EXPLAIN QUERY <selector> <start> <end> [<operation>]
                       What the query costs
  EXPLAIN DELETE ...   What the same DELETE would remove
  EXPLAIN RETENTION SET <selector> <limit>
  EXPLAIN RETENTION REMOVE <selector>
                       What would expire at once
  EXPLAIN MERGE        The merges of files on disk that wait
  RETENTION
  RETENTION SET <selector> <limit>
  RETENTION REMOVE <selector>
  ROLLUP
  ROLLUP SET <selector> EVERY <width> [OF <function>,...] [KEEP <limit>] [AS <name>]
                       Keep the MIN, MAX, SUM, and COUNT of each period, or some of them
  ROLLUP REMOVE <name>
  LIST METRICS
  LIST LABELS [<selector>]
  LIST VALUES <label> [<selector>]
  LIST SERIES <selector>
  TOP METRICS | LABELS | VALUES <label> [LIMIT <count>]
  MEMORY [<selector>]
  DELETE <series> <start> <end>
  DELETE <series> ALL
  DELETE MATCHING <selector> <start> <end>
  DELETE MATCHING <selector> ALL
  BACKUP START [<name>]
                       Wait until a backup is complete, which can take hours
  BACKUP STATUS
  AUDIT [<count>]      Who deleted points or changed rules, and what was refused
  INFO
  HELLO [<version>]    Which versions of the protocol the server speaks, and what it can do
  REPLICA              The role of this server, how far it is behind, and its replicas
  REPLICA PROMOTE [FORCE | ALONE]
                       Make this replica the primary, which can take 30 seconds
  REPLICA OF <address> Follow another primary

Files:
  IMPORT <file> [INTO <series>] [PRECISION ns|us|ms|s] [AS csv|jsonl|influx]
  EXPORT <file> <selector> [<start> <end>] [AS csv|jsonl]

Charts and live views:
  CHART <selector> <start> <end> [<operation>]
  LIVE <selector> [<period>] [<operation>]
                       The last 5 minutes, or the last <period>, until you press Q
  TOP                  The server, until you press Q
  LATENCY [<period>]   How long answers take, measured for 10 seconds or <period>

A time is in milliseconds since 1970, or relative: now, -1h, -1h30m, or now+5s.
A period, such as 5m, and a relative time use the units ms, s, m, h, d, w, and y.

A series is a metric name with optional labels:
  cpu.usage
  cpu.usage{host=\"web-01\",region=\"lagos\"}

A selector finds every series of a metric, optionally with conditions on labels:
  cpu.usage
  cpu.usage{region=\"lagos\",host!=\"web-01\"}
  cpu.usage{host=~\"web-.*\",host!~\".*-test\",region,!rack}

A limit says how long points are kept, such as 12h, 30d, 1y, or forever.

Lists are in ascending order, and can be read in parts:
  LIST METRICS LIMIT 100
  LIST METRICS AFTER cpu.usage LIMIT 100
Names with spaces or other special characters are in quotes, such as \"room 1\".

Operations, which are applied to each series:
  FIRST <count>
  LAST <count>
  MIN | MAX | SUM | COUNT | AVG | RATE
      [EVERY <period>]                     One result per period
      [BY <label>,... | COMBINED]          Combine series by labels, or all of them

Local commands:
  HELP, ?, .help       Show this help
  CLEAR, .clear        Clear the terminal
  DOCTOR, .doctor      Check the connection, the password, and the server
  AUTH                 Log in again. The password isn't shown while you type it
  QUIT, EXIT, Q        Exit interactive mode

Typing:
  Tab                  Complete a command or a word of a query
  Right arrow          Accept the gray hint

Output:
  --json, --csv        For other programs
  --raw                As the server sent it

Connection:
  nova-cli --address 127.0.0.1:7422
  nova-cli -h 127.0.0.1 -p 7422
  NOVA_ADDRESS, NOVA_HOST, and NOVA_PORT are supported

Password:
  nova-cli --password-file <file>
  NOVA_PASSWORD_FILE and NOVA_PASSWORD are supported. Without them, nova-cli asks"
}

#[cfg(test)]
mod tests {
    use super::{LocalCommand, command_help, parse_local_command};
    use crate::syntax::COMMANDS;

    #[test]
    fn help_describes_every_command() {
        for command in COMMANDS {
            assert!(command_help().contains(command), "{command}");
        }
    }

    #[test]
    fn recognizes_local_commands() {
        assert_eq!(parse_local_command("HELP"), Some(LocalCommand::Help));
        assert_eq!(parse_local_command("?"), Some(LocalCommand::Help));
        assert_eq!(parse_local_command(".clear"), Some(LocalCommand::Clear));
        assert_eq!(parse_local_command("doctor"), Some(LocalCommand::Doctor));
        assert_eq!(parse_local_command("q"), Some(LocalCommand::Quit));
        assert_eq!(parse_local_command("PING"), None);
    }
}

//! Options of the command line.

use std::path::PathBuf;

use clap::{ArgAction, Parser};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 7422;

#[derive(Debug, Parser)]
#[command(
    name = "nova-cli",
    version,
    about = "Command-line client for Nova",
    disable_help_flag = true
)]
pub struct Arguments {
    /// Print help.
    #[arg(long, action = ArgAction::Help)]
    pub help: Option<bool>,
    /// Full Nova server address. Overrides --host and --port.
    #[arg(long, env = "NOVA_ADDRESS")]
    pub address: Option<String>,
    /// Nova server host.
    #[arg(short = 'h', long, default_value = DEFAULT_HOST, env = "NOVA_HOST")]
    pub host: String,
    /// Nova server port.
    #[arg(short = 'p', long, default_value_t = DEFAULT_PORT, env = "NOVA_PORT")]
    pub port: u16,
    /// Print raw server responses without terminal formatting.
    #[arg(long)]
    pub raw: bool,
    /// Disable ANSI colors.
    #[arg(long)]
    pub no_color: bool,
    /// Disable interactive command history.
    #[arg(long)]
    pub no_history: bool,
    /// Command history file path.
    #[arg(long, env = "NOVA_CLI_HISTORY")]
    pub history_file: Option<PathBuf>,
    /// Command and arguments, for example: WRITE cpu 1000 42.5
    ///
    /// When omitted, nova-cli starts an interactive session against the server.
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}

impl Arguments {
    pub fn server_address(&self) -> String {
        self.address
            .clone()
            .unwrap_or_else(|| format!("{}:{}", self.host, self.port))
    }
}

#[cfg(test)]
mod tests {
    use super::Arguments;
    use clap::Parser as _;

    #[test]
    fn builds_address_from_host_and_port() {
        let arguments = Arguments {
            help: None,
            address: None,
            host: "localhost".to_owned(),
            port: 9999,
            raw: false,
            no_color: false,
            no_history: false,
            history_file: None,
            command: Vec::new(),
        };

        assert_eq!(arguments.server_address(), "localhost:9999");
    }

    #[test]
    fn address_overrides_host_and_port() {
        let arguments = Arguments {
            help: None,
            address: Some("10.0.0.1:7000".to_owned()),
            host: "localhost".to_owned(),
            port: 9999,
            raw: false,
            no_color: false,
            no_history: false,
            history_file: None,
            command: Vec::new(),
        };

        assert_eq!(arguments.server_address(), "10.0.0.1:7000");
    }

    #[test]
    fn parses_short_host_and_port_flags() {
        let arguments =
            Arguments::try_parse_from(["nova-cli", "-h", "localhost", "-p", "9999", "PING"])
                .expect("short host and port flags should parse");

        assert_eq!(arguments.server_address(), "localhost:9999");
        assert_eq!(arguments.command, ["PING"]);
    }

    #[test]
    fn parses_address_override_with_trailing_command() {
        let arguments = Arguments::try_parse_from([
            "nova-cli",
            "--address",
            "10.0.0.1:7000",
            "-h",
            "localhost",
            "-p",
            "9999",
            "INFO",
        ])
        .expect("address override and trailing command should parse");

        assert_eq!(arguments.server_address(), "10.0.0.1:7000");
        assert_eq!(arguments.command, ["INFO"]);
    }
}

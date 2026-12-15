//! Options of the command line.

use std::path::PathBuf;

use clap::{ArgAction, Parser};

use crate::output::Format;

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 7422;

#[derive(Debug, Parser)]
#[command(
    name = "nova-cli",
    version,
    about = "Command-line client for Nova",
    disable_help_flag = true
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an option of its own"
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
    /// The user to log in as, if the server has several.
    #[arg(long, value_name = "NAME", env = "NOVA_USER", value_parser = user_name)]
    pub user: Option<String>,
    /// File that contains the password, if the server has one. It can also be in the environment variable
    /// `NOVA_PASSWORD`, but not in an option, since other users could see it there.
    // The help doesn't show the value, because it could be the password by mistake.
    #[arg(
        long,
        value_name = "FILE",
        env = "NOVA_PASSWORD_FILE",
        hide_env_values = true
    )]
    pub password_file: Option<PathBuf>,
    /// Encrypt the connection, and trust the servers that this system trusts, such as those with a certificate from a
    /// well-known issuer.
    #[arg(long)]
    pub tls: bool,
    /// Encrypt the connection, and only trust a server with a certificate in this PEM file, or with one that was issued
    /// with them.
    #[arg(long, value_name = "FILE", env = "NOVA_TLS_CA")]
    pub tls_ca: Option<PathBuf>,
    /// Print raw server responses without terminal formatting.
    #[arg(long, group = "format")]
    pub raw: bool,
    /// Print one line of JSON for each command.
    #[arg(long, group = "format")]
    pub json: bool,
    /// Print CSV with a header, and errors to the error output.
    #[arg(long, group = "format")]
    pub csv: bool,
    /// Disable ANSI colors.
    #[arg(long)]
    pub no_color: bool,
    /// Disable interactive command history.
    #[arg(long)]
    pub no_history: bool,
    /// Command history file path.
    #[arg(long, env = "NOVA_CLI_HISTORY")]
    pub history_file: Option<PathBuf>,
    /// The password in `redis-cli`. It is only known so that the error can say what to do instead.
    #[arg(short = 'a', hide = true, num_args = 0..=1, default_missing_value = "")]
    pub password: Option<String>,
    /// The number of the database in `redis-cli`.
    #[arg(short = 'n', hide = true, num_args = 0..=1, default_missing_value = "")]
    pub database: Option<String>,
    /// Command and arguments, for example: WRITE cpu 1000 42.5
    ///
    /// When omitted, nova-cli starts an interactive session against the server.
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}

impl Arguments {
    pub fn format(&self) -> Format {
        match (self.raw, self.json, self.csv) {
            (true, _, _) => Format::Raw,
            (_, true, _) => Format::Json,
            (_, _, true) => Format::Csv,
            _ => Format::Table,
        }
    }

    /// Says what to do instead of an option that only `redis-cli` has. Never repeats its value.
    pub fn mistake(&self) -> Option<&'static str> {
        if self.password.is_some() {
            Some(
                "there is no option -a, because other users can see the command line, and your shell keeps it in \
                 its history. Put the password into a file and give its name with --password-file or \
                 NOVA_PASSWORD_FILE, or set NOVA_PASSWORD",
            )
        } else if self.database.is_some() {
            Some("there is no option -n, because a server has only one database")
        } else {
            None
        }
    }

    pub fn server_address(&self) -> String {
        self.address
            .clone()
            .unwrap_or_else(|| format!("{}:{}", self.host, self.port))
    }
}

/// Accepts what the server accepts as a name. Anything else could be a part of another command.
fn user_name(name: &str) -> Result<String, &'static str> {
    let is_allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte);
    if (1..=64).contains(&name.len()) && name.bytes().all(is_allowed) {
        Ok(name.to_owned())
    } else {
        Err("the name of a user has 1 to 64 letters, digits, `_`, `-`, or `.`")
    }
}

#[cfg(test)]
mod tests {
    use super::{Arguments, Format};
    use clap::Parser as _;

    #[test]
    fn builds_address_from_host_and_port() {
        let arguments = Arguments {
            help: None,
            address: None,
            host: "localhost".to_owned(),
            port: 9999,
            user: None,
            password_file: None,
            tls: false,
            tls_ca: None,
            raw: false,
            json: false,
            csv: false,
            no_color: false,
            no_history: false,
            history_file: None,
            password: None,
            database: None,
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
            user: None,
            password_file: None,
            tls: false,
            tls_ca: None,
            raw: false,
            json: false,
            csv: false,
            no_color: false,
            no_history: false,
            history_file: None,
            password: None,
            database: None,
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
    fn options_of_redis_are_explained() {
        for (flags, expected) in [
            (&["-a", "hunter2", "PING"][..], "--password-file"),
            (&["-ahunter2"], "--password-file"),
            (&["-a"], "--password-file"),
            (&["-n", "1"], "only one database"),
        ] {
            let arguments = Arguments::try_parse_from([&["nova-cli"], flags].concat()).unwrap();
            let mistake = arguments.mistake().unwrap();
            assert!(mistake.contains(expected), "{flags:?}: {mistake}");
        }
        // After the start of a command, they are words of it.
        let arguments = Arguments::try_parse_from(["nova-cli", "PING", "-a", "-n"]).unwrap();
        assert_eq!(arguments.mistake(), None);
        assert_eq!(arguments.command, ["PING", "-a", "-n"]);
    }

    #[test]
    fn formats_exclude_each_other() {
        let parse = |flags: &[&str]| Arguments::try_parse_from([&["nova-cli"], flags].concat());
        for (flags, format) in [
            (&[][..], Format::Table),
            (&["--raw"], Format::Raw),
            (&["--json"], Format::Json),
            (&["--csv"], Format::Csv),
        ] {
            assert_eq!(parse(flags).unwrap().format(), format);
        }
        assert!(parse(&["--json", "--csv"]).is_err());
    }

    #[test]
    fn times_before_now_are_not_taken_for_options() {
        let arguments = Arguments::try_parse_from(["nova-cli", "RANGE", "cpu", "-1h", "now"]);
        assert_eq!(arguments.unwrap().command, ["RANGE", "cpu", "-1h", "now"]);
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

//! The password for servers that have one, and where it comes from.

use std::{
    env::VarError,
    fmt,
    fs::File,
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, anyhow, bail, ensure};
use rustix::termios::{
    LocalModes, OptionalActions, SpecialCodeIndex, Termios, tcgetattr, tcsetattr,
};

/// The environment variable that can hold the password itself. The server reads the same one.
pub const PASSWORD_VARIABLE: &str = "NOVA_PASSWORD";
const MIN_BYTES: usize = 16;
const MAX_BYTES: usize = 128;
/// The longest password with a line break of any kind after it.
const MAX_FILE_BYTES: u64 = MAX_BYTES as u64 + 2;

const CTRL_C: u8 = 0x03;

/// A password, which is only shown to the server.
#[derive(Clone)]
pub struct Login {
    user: Option<String>,
    password: String,
    /// Where it comes from, for messages.
    origin: String,
}

impl fmt::Debug for Login {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Login([hidden])")
    }
}

impl Login {
    /// Accepts only what can be the password of a server, so that a mistake doesn't count as an attempt
    /// to guess it. The error doesn't repeat the password.
    fn new(user: Option<&str>, password: &str, origin: String) -> Result<Self, String> {
        let length = password.len();
        if !(MIN_BYTES..=MAX_BYTES).contains(&length) {
            return Err(format!(
                "a password has {MIN_BYTES} to {MAX_BYTES} bytes, but this one has {length}"
            ));
        }
        if password.contains(|letter: char| letter.is_whitespace() || letter.is_control()) {
            return Err(
                "a password can't contain spaces, line breaks, or control characters".to_owned(),
            );
        }
        Ok(Self {
            user: user.map(str::to_owned),
            password: password.to_owned(),
            origin,
        })
    }

    /// Accepts what a person typed.
    pub fn typed(user: Option<&str>, password: &str) -> Result<Self, String> {
        Self::new(user, password, "that was typed".to_owned())
    }

    /// Takes the password from a file, or else from [`PASSWORD_VARIABLE`]. The rules are those of the
    /// server, so both can use the same file.
    pub fn find(
        user: Option<&str>,
        file: Option<&Path>,
        variable: Result<String, VarError>,
    ) -> anyhow::Result<Option<Self>> {
        if let Some(path) = file {
            return read_file(path)
                .and_then(|password| {
                    Self::new(user, &password, format!("in {}", path.display()))
                        .map_err(|error| anyhow!(error))
                })
                .with_context(|| format!("could not read {}", name_of(path)))
                .map(Some);
        }
        match variable {
            Ok(password) => Self::new(user, &password, format!("in {PASSWORD_VARIABLE}"))
                .map_err(|error| anyhow!("{PASSWORD_VARIABLE} is invalid: {error}"))
                .map(Some),
            Err(VarError::NotPresent) => Ok(None),
            // The error contains the value.
            Err(VarError::NotUnicode(_)) => bail!("{PASSWORD_VARIABLE} is not valid UTF-8"),
        }
    }

    /// The command that logs in.
    pub fn command(&self) -> String {
        match &self.user {
            Some(user) => format!("AUTH {user} {}", self.password),
            None => format!("AUTH {}", self.password),
        }
    }

    /// Where the password comes from, such as "in `NOVA_PASSWORD`".
    pub fn origin(&self) -> &str {
        &self.origin
    }
}

/// Names a password file without showing a password that was given in place of its path.
///
/// The server does the same. This only shows what exists on the disk. It is enough to find a mistake in a path,
/// and a password isn't there.
fn name_of(path: &Path) -> String {
    let exists = |path: &&Path| path.symlink_metadata().is_ok();
    if exists(&path) {
        return format!("the password file {}", path.display());
    }
    // The last one of a relative path is empty.
    let parents = path.ancestors().filter(|part| !part.as_os_str().is_empty());
    let found = match parents.into_iter().find(exists) {
        Some(part) => format!("of its path, only {} can be found", part.display()),
        None => "its path can't be found in the current directory".to_owned(),
    };
    format!(
        "the password file: {found}. The rest isn't shown, because it could be the password itself, which belongs \
         in {PASSWORD_VARIABLE}"
    )
}

fn read_file(path: &Path) -> anyhow::Result<String> {
    // Not more than necessary, in case it is a device or the wrong file.
    let mut contents = Vec::new();
    File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut contents)?;
    ensure!(
        contents.len() as u64 <= MAX_FILE_BYTES,
        "it has more than the {MAX_BYTES} bytes that a password can have"
    );
    // The error of the standard library contains the bytes.
    let Ok(mut password) = String::from_utf8(contents) else {
        bail!("it is not valid UTF-8");
    };
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    Ok(password)
}

/// Whether a command can contain a password, so that it must not be shown or saved.
pub fn is_secret(command: &str) -> bool {
    let name = command.split_whitespace().next().unwrap_or_default();
    ["AUTH", "HELLO"]
        .iter()
        .any(|secret| name.eq_ignore_ascii_case(secret))
}

/// Returns what follows `AUTH`, or `None` for any other command.
pub fn auth_arguments(command: &str) -> Option<Vec<&str>> {
    let mut words = command.split_whitespace();
    let name = words.next()?;
    name.eq_ignore_ascii_case("AUTH").then(|| words.collect())
}

/// Asks the person at the terminal for a password, without showing what they type. Returns `None` if they
/// don't want to give one.
///
/// This uses the terminal even if the output goes to a file.
pub fn ask(question: &str) -> io::Result<Option<String>> {
    let opened = File::options().read(true).write(true).open("/dev/tty")?;
    let mut terminal = &opened;
    let hidden = Hidden::start(terminal)?;
    terminal.write_all(question.as_bytes())?;

    let mut typed = Vec::new();
    let mut buffer = [0; 1024];
    while !typed.ends_with(b"\n") {
        match terminal.read(&mut buffer) {
            // Ctrl-D.
            Ok(0) => break,
            Ok(length) => typed.extend_from_slice(&buffer[..length]),
            // The size of the window can change meanwhile.
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
        if typed.ends_with(&[CTRL_C]) {
            typed.clear();
            break;
        }
    }
    drop(hidden);
    if !typed.ends_with(b"\n") {
        terminal.write_all(b"\n")?;
    }
    let typed = String::from_utf8(typed)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "that is not valid UTF-8"))?;
    let password = typed.trim_end_matches(['\r', '\n']);
    Ok((!password.is_empty()).then(|| password.to_owned()))
}

/// A terminal that doesn't show what is typed, as long as this exists.
struct Hidden<'a> {
    terminal: &'a File,
    original: Termios,
}

impl<'a> Hidden<'a> {
    fn start(terminal: &'a File) -> io::Result<Self> {
        let original = tcgetattr(terminal)?;
        let mut modes = original.clone();
        modes
            .local_modes
            .remove(LocalModes::ECHO | LocalModes::ISIG);
        modes
            .local_modes
            .insert(LocalModes::ICANON | LocalModes::ECHONL);
        // Ctrl-C ends the line instead of the program, which would leave the terminal as it is now.
        modes.special_codes[SpecialCodeIndex::VEOL] = CTRL_C;
        // What was typed before the question isn't the password.
        tcsetattr(terminal, OptionalActions::Flush, &modes)?;
        Ok(Self { terminal, original })
    }
}

impl Drop for Hidden<'_> {
    fn drop(&mut self) {
        let _ = tcsetattr(self.terminal, OptionalActions::Now, &self.original);
    }
}

#[cfg(test)]
mod tests {
    use std::{env::VarError, ffi::OsString, fs, path::Path};

    use tempfile::tempdir;

    use super::{Login, MAX_BYTES, MIN_BYTES, auth_arguments, is_secret};

    const GOOD: &str = "correct-horse-battery";

    fn find(file: Option<&Path>, variable: Option<&str>) -> Result<Option<String>, String> {
        let variable = variable.map(str::to_owned).ok_or(VarError::NotPresent);
        Login::find(None, file, variable)
            .map(|login| login.map(|login| login.command()))
            .map_err(|error| format!("{error:#}"))
    }

    #[test]
    fn a_file_comes_before_the_variable() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        assert_eq!(find(None, None), Ok(None));
        let from_variable = format!("AUTH {GOOD}");
        assert_eq!(find(None, Some(GOOD)), Ok(Some(from_variable)));
        for end in ["", "\n", "\r\n"] {
            fs::write(&file, format!("from-a-file-{GOOD}{end}")).unwrap();
            let expected = Ok(Some(format!("AUTH from-a-file-{GOOD}")));
            assert_eq!(find(Some(&file), Some(GOOD)), expected);
        }
        // It isn't replaced by the variable if it can't be used.
        fs::remove_file(&file).unwrap();
        let error = find(Some(&file), Some(GOOD)).unwrap_err();
        assert!(
            error.contains(&directory.path().display().to_string()),
            "{error}"
        );
    }

    #[test]
    fn a_user_is_named_if_there_is_one() {
        let login = Login::find(Some("grafana"), None, Ok(GOOD.to_owned()));
        let login = login.unwrap().unwrap();
        assert_eq!(login.command(), format!("AUTH grafana {GOOD}"));
    }

    /// Otherwise, a password that the server accepts could be unusable here.
    #[test]
    fn the_rules_are_those_of_the_server() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        let shortest = "x".repeat(MIN_BYTES);
        let longest = "x".repeat(MAX_BYTES);
        for contents in [
            "",
            "\n",
            GOOD,
            &shortest,
            &shortest[1..],
            &longest,
            &format!("{longest}\n"),
            &format!("{longest}\r\n"),
            &format!("{longest}x"),
            &format!("{longest}\n\n\n"),
            "two words-two words",
            "correct-horse-battery\n\n",
            "correct-horse\tbattery",
            "correct-horse-\u{1b}battery",
            "pässwörter-mit-umlaut",
            "ideographic\u{3000}space-here",
        ] {
            fs::write(&file, contents).unwrap();
            let server = nova_server::read_password(Some(&file), Err(VarError::NotPresent));
            let client = find(Some(&file), None);
            assert_eq!(client.is_ok(), server.is_ok(), "{contents:?}");
            if let Ok(Some(password)) = server {
                let command = format!("AUTH {}", password.reveal());
                assert_eq!(client, Ok(Some(command)));
            }
            let server = nova_server::read_password(None, Ok(contents.to_owned()));
            let client = find(None, Some(contents));
            assert_eq!(client.is_ok(), server.is_ok(), "{contents:?}");
        }
    }

    /// A password in place of the path must not show up, and a wrong path has to be found.
    #[test]
    fn paths_are_named_as_by_the_server() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        fs::write(&file, "short").unwrap();
        for path in [
            Path::new(GOOD),
            Path::new("/correct/horse+battery=="),
            Path::new("correct/horse+battery=="),
            &directory.path().join("correct/horse"),
            &file,
            directory.path(),
        ] {
            let client = find(Some(path), None).unwrap_err();
            let server = nova_server::read_password(Some(path), Err(VarError::NotPresent));
            let server = format!("{:#}", server.unwrap_err());
            let name = |error: &str| {
                error
                    .split_once("the password file")
                    .unwrap()
                    .1
                    .split(": ")
                    .next()
                    .map(str::to_owned)
            };
            assert_eq!(name(&client), name(&server));
            assert!(!client.contains("horse"), "{client}");
        }
    }

    #[test]
    fn errors_do_not_show_the_password() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        for secret in [
            "hunter2",
            "hunter2 with some more words",
            "hunter2\u{7}-hunter2",
        ] {
            fs::write(&file, secret).unwrap();
            for error in [find(Some(&file), None), find(None, Some(secret))] {
                let error = error.unwrap_err();
                assert!(!error.contains("hunter2"), "{error}");
            }
        }
        fs::write(&file, b"hunter2-hunter2-\xff").unwrap();
        let error = find(Some(&file), None).unwrap_err();
        assert!(
            error.contains("UTF-8") && !error.contains("hunter2"),
            "{error}"
        );
        let variable = Err(VarError::NotUnicode(OsString::from("hunter2")));
        let error = format!("{:?}", Login::find(None, None, variable).unwrap_err());
        assert!(!error.contains("hunter2"), "{error}");
        let login = Login::typed(Some("hunter2"), "hunter2-hunter2-hunter2").unwrap();
        assert!(!format!("{login:?}").contains("hunter2"));
    }

    #[test]
    fn knows_commands_with_passwords() {
        for command in [
            "AUTH",
            "auth x",
            " Auth\tx y",
            "HELLO 3 AUTH default x",
            "hello",
        ] {
            assert!(is_secret(command), "{command}");
        }
        for command in ["", "PING", "AUTHOR x", "WRITE auth 1 2"] {
            assert!(!is_secret(command), "{command}");
            assert_eq!(auth_arguments(command), None);
        }
        assert_eq!(auth_arguments("auth"), Some(vec![]));
        assert_eq!(auth_arguments(" AUTH a  b "), Some(vec!["a", "b"]));
    }
}

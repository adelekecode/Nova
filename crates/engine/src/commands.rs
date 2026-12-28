//! Changes other than points that the log holds as well, so that replicas get them in the same order: deletions and
//! retention rules. Only an engine with replication writes them.
//!
//! The record is durable in the log before the file that the change is kept in is replaced, and the log decides: if
//! the file can't be stored afterwards, the change is carried out again before anything else is written, and a start
//! after a crash carries out the last command of the last log if the files lack it.

use std::time::{Duration, Instant};

use nova_index::IndexError;
use nova_storage::{Wal, WalFrame};
use nova_types::{Retention, Selector, SeriesKey};
use tracing::{info, warn};

use crate::{
    ActiveLog, Description, EngineError, RetentionRule, Rollup, RollupFunctions, RollupOutput,
    Shared, WalError,
    deletions::{Request, deletion_of},
    logged::Logged,
    logs,
    replication::command_text,
    rollups::{FinishedRound, Rollups, series_of},
};

const DELETE_SERIES: u8 = 1;
const DELETE_MATCHING: u8 = 2;
const SET_RETENTION: u8 = 3;
const REMOVE_RETENTION: u8 = 4;
const SET_ROLLUP: u8 = 5;
const REMOVE_ROLLUP: u8 = 6;
const CREATE_SERIES: u8 = 7;
/// A rollup from one series into another, as `TS.CREATERULE` makes it. Its record has the keys of the source and the
/// destination, each as its metric, the number of labels, and the name and value of each, and then the rest of that of
/// [`SET_ROLLUP`] after the selector. As text, two of the longest keys could take more than a record can hold.
const SET_SERIES_ROLLUP: u8 = 8;
/// How far a rollup is on the server that calculates it. See [`FinishedRound`]. Its record has the name, then each part
/// in order.
const FINISH_ROUND: u8 = 9;
/// The newest kind of command in logs. See `nova_storage::WRITTEN_FORMATS`, which says what a new one asks for.
pub const NEWEST_COMMAND: u8 = FINISH_ROUND;
/// The functions of a rollup, by the bit that stands for each in a record. Only a rollup into one series has the
/// last.
const FUNCTIONS: [RollupFunctions; 5] = [
    RollupFunctions::MIN,
    RollupFunctions::MAX,
    RollupFunctions::SUM,
    RollupFunctions::COUNT,
    RollupFunctions::AVG,
];

/// A change that isn't a write of points.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    DeleteSeries {
        series: SeriesKey,
        start: i64,
        end: i64,
    },
    DeleteMatching {
        selector: Selector,
        start: i64,
        end: i64,
    },
    SetRetention {
        selector: Selector,
        retention: Retention,
    },
    RemoveRetention {
        selector: Selector,
    },
    /// Adds or changes a rollup. When it was created decides where its values begin, so it is part of the command.
    SetRollup {
        rollup: Rollup,
        created: i64,
    },
    RemoveRollup {
        name: String,
    },
    /// Describes series, as one request did.
    CreateSeries {
        series: Vec<(SeriesKey, Description)>,
    },
    /// Says which points the values of a rollup have. It changes nothing on the server that wrote it.
    FinishRound(FinishedRound),
}

impl Command {
    /// Returns the bytes of the record: what kind of command it is, then its parts. Text comes with its length.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::InvalidRollup`] for a rollup into one series whose selector or name isn't the key of a
    /// series.
    pub fn encode(&self) -> Result<Vec<u8>, EngineError> {
        let mut writer = Writer(Vec::new());
        match self {
            Self::DeleteSeries { series, start, end } => {
                writer.byte(DELETE_SERIES);
                writer.text(&series.to_string());
                writer.number(*start);
                writer.number(*end);
            }
            Self::DeleteMatching {
                selector,
                start,
                end,
            } => {
                writer.byte(DELETE_MATCHING);
                writer.text(&selector.to_string());
                writer.number(*start);
                writer.number(*end);
            }
            Self::SetRetention {
                selector,
                retention,
            } => {
                writer.byte(SET_RETENTION);
                writer.text(&selector.to_string());
                writer.retention(*retention);
            }
            Self::RemoveRetention { selector } => {
                writer.byte(REMOVE_RETENTION);
                writer.text(&selector.to_string());
            }
            Self::SetRollup { rollup, created } => {
                match rollup.output {
                    RollupOutput::Named => {
                        writer.byte(SET_ROLLUP);
                        writer.text(&rollup.name);
                        writer.text(&rollup.selector.to_string());
                    }
                    RollupOutput::Series => {
                        let (source, destination) = series_of(rollup)?;
                        writer.byte(SET_SERIES_ROLLUP);
                        writer.key(&source);
                        writer.key(&destination);
                    }
                }
                writer.number(rollup.width_ms);
                let functions = FUNCTIONS.iter().enumerate();
                let bits = functions.fold(0_u8, |bits, (bit, function)| {
                    bits | (u8::from(rollup.functions.contains(*function)) << bit)
                });
                writer.byte(bits);
                writer.retention(rollup.retention);
                writer.number(*created);
            }
            Self::RemoveRollup { name } => {
                writer.byte(REMOVE_ROLLUP);
                writer.text(name);
            }
            Self::CreateSeries { series } => {
                writer.byte(CREATE_SERIES);
                writer.count(series.len());
                for (key, description) in series {
                    writer.text(&key.to_string());
                    match description.retention {
                        None => writer.byte(0),
                        Some(retention) => {
                            writer.byte(1);
                            writer.retention(retention);
                        }
                    }
                    writer.count(description.labels.len());
                    for (name, value) in &description.labels {
                        writer.text(name);
                        writer.text(value);
                    }
                }
            }
            Self::FinishRound(round) => {
                writer.byte(FINISH_ROUND);
                writer.text(&round.name);
                writer.position(round.set_at);
                writer.position(round.covered);
                writer.number(round.complete);
                writer.number(round.frozen);
                writer.byte(u8::from(round.is_settled));
            }
        }
        Ok(writer.0)
    }

    /// Reads a record that [`Command::encode`] wrote.
    ///
    /// # Errors
    ///
    /// Returns an error if the record is damaged, or a newer version of Nova wrote a kind that this one doesn't know.
    pub fn decode(bytes: &[u8]) -> Result<Self, EngineError> {
        let mut reader = Reader(bytes);
        let command = match reader.byte()? {
            DELETE_SERIES => Self::DeleteSeries {
                series: reader.parsed()?,
                start: reader.number()?,
                end: reader.number()?,
            },
            DELETE_MATCHING => Self::DeleteMatching {
                selector: reader.parsed()?,
                start: reader.number()?,
                end: reader.number()?,
            },
            SET_RETENTION => Self::SetRetention {
                selector: reader.parsed()?,
                retention: reader.retention()?,
            },
            REMOVE_RETENTION => Self::RemoveRetention {
                selector: reader.parsed()?,
            },
            code @ (SET_ROLLUP | SET_SERIES_ROLLUP) => {
                let (named, series, known) = if code == SET_ROLLUP {
                    let named = (reader.text()?, reader.parsed()?);
                    (Some(named), None, FUNCTIONS.len() - 1)
                } else {
                    let series = (reader.key()?, reader.key()?);
                    (None, Some(series), FUNCTIONS.len())
                };
                let width_ms = reader.number()?;
                let bits = reader.byte()?;
                let functions = FUNCTIONS.iter().enumerate();
                let functions = functions
                    .filter(|(bit, _)| bits & (1 << bit) != 0)
                    .fold(RollupFunctions::default(), |all, (_, function)| {
                        all.with(*function)
                    });
                if bits >> known != 0 {
                    return Err(damaged());
                }
                let retention = reader.retention()?;
                let rollup = match (named, series) {
                    (Some((name, selector)), _) => Rollup {
                        name,
                        selector,
                        width_ms,
                        functions,
                        retention,
                        output: RollupOutput::Named,
                    },
                    (None, Some((source, destination))) => {
                        Rollup::into_series(&source, &destination, functions, width_ms, retention)
                    }
                    (None, None) => return Err(damaged()),
                };
                Self::SetRollup {
                    rollup,
                    created: reader.number()?,
                }
            }
            REMOVE_ROLLUP => Self::RemoveRollup {
                name: reader.text()?,
            },
            CREATE_SERIES => {
                let count = reader.count()?;
                let mut series = Vec::new();
                for _ in 0..count {
                    let key = reader.parsed()?;
                    let retention = match reader.byte()? {
                        0 => None,
                        1 => Some(reader.retention()?),
                        _ => return Err(damaged()),
                    };
                    let mut labels = Vec::new();
                    for _ in 0..reader.count()? {
                        labels.push((reader.text()?, reader.text()?));
                    }
                    series.push((key, Description { retention, labels }));
                }
                Self::CreateSeries { series }
            }
            FINISH_ROUND => Self::FinishRound(FinishedRound {
                name: reader.text()?,
                set_at: reader.position()?,
                covered: reader.position()?,
                complete: reader.number()?,
                frozen: reader.number()?,
                is_settled: match reader.byte()? {
                    0 => false,
                    1 => true,
                    _ => return Err(damaged()),
                },
            }),
            _ => return Err(WalError::UnsupportedRecord.into()),
        };
        if !reader.0.is_empty() {
            return Err(damaged());
        }
        Ok(command)
    }

    /// Returns whether a record is a [`Command::FinishRound`], without reading the rest.
    pub fn is_round(bytes: &[u8]) -> bool {
        bytes.first() == Some(&FINISH_ROUND)
    }

    /// Returns whether an encoded command deletes points.
    fn is_encoded_deletion(encoded: &[u8]) -> bool {
        matches!(encoded.first(), Some(&(DELETE_SERIES | DELETE_MATCHING)))
    }

    /// Returns whether two encoded commands that follow each other directly can have been carried out together.
    pub fn are_joined(before: &[u8], after: &[u8]) -> bool {
        Self::is_encoded_deletion(before) && Self::is_encoded_deletion(after)
    }

    /// Returns whether it deletes points, which starts a new log.
    pub const fn deletes(&self) -> bool {
        matches!(
            self,
            Self::DeleteSeries { .. } | Self::DeleteMatching { .. }
        )
    }
}

/// Where the record of a command comes from.
#[derive(Clone, Copy, Debug)]
pub enum Record<'a> {
    /// It is the engine's own change. The log gets a record of it with replication.
    New,
    /// A primary sent it, and the log gets the change exactly as it came, so that both logs have the same changes.
    Given(&'a [u8]),
    /// The log has it already, and it is carried out again.
    Logged,
}

impl Command {
    /// Changes the rules as it says. Returns whether they changed.
    pub fn change_rules(
        &self,
        rules: &mut Vec<RetentionRule>,
        rollups: &Rollups,
    ) -> Result<bool, EngineError> {
        match self {
            Self::SetRetention {
                selector,
                retention,
            } => {
                if let Some(rule) = rollups.output_selected(selector) {
                    return Err(EngineError::RollupOutput(rule.rollup.name.clone()));
                }
                rules.retain(|rule| rule.selector != *selector);
                rules.push(RetentionRule {
                    selector: selector.clone(),
                    retention: *retention,
                });
                Ok(true)
            }
            Self::RemoveRetention { selector } => {
                let before = rules.len();
                rules.retain(|rule| rule.selector != *selector);
                Ok(rules.len() < before)
            }
            _ => Ok(false),
        }
    }
}

impl Shared {
    /// Carries out a command. Returns whether it changed something, which only rules tell.
    pub fn run(&self, command: &Command, record: Record<'_>) -> Result<bool, EngineError> {
        if command.deletes() {
            self.delete(command, record)?;
            return Ok(true);
        }
        let mut log = self.lock_log();
        self.finish_command(&mut log)?;
        self.carry_out(&mut log, command, record)
    }

    /// Carries out a command while the log is locked. If the log has a record of it, and something fails after that,
    /// it is carried out again before anything else is written.
    pub fn carry_out(
        &self,
        log: &mut ActiveLog,
        command: &Command,
        record: Record<'_>,
    ) -> Result<bool, EngineError> {
        let mut in_log = matches!(record, Record::Logged);
        // Only with replication, the log gets a record of the command.
        if !in_log && self.replication.get().is_some() {
            self.leave_suspect_log(log)?;
        }
        let mut result = self.carry_out_once(log, command, record, &mut in_log);
        // The primary's log has every change that it sends, so this log needs it as well, or the positions of the two
        // differ. It can change nothing, as when the copy that the replica started from has it already.
        if matches!(record, Record::Given(_)) && !in_log && result.is_ok() {
            match self.log_command(log, command, record) {
                Ok(logged) => in_log = logged,
                Err(error) => result = Err(error),
            }
        }
        if result.is_err() && in_log {
            log.unfinished = Some(vec![command.clone()]);
        }
        result
    }

    fn carry_out_once(
        &self,
        log: &mut ActiveLog,
        command: &Command,
        record: Record<'_>,
        in_log: &mut bool,
    ) -> Result<bool, EngineError> {
        match command {
            Command::DeleteSeries { .. } | Command::DeleteMatching { .. } => {
                let request = Request::new(command, record, deletion_of(command)?);
                let results = self.delete_group(log, &[request], in_log);
                results.into_iter().collect::<Result<(), _>>()?;
                Ok(true)
            }
            Command::SetRetention { .. } | Command::RemoveRetention { .. } => self.change_rules(
                |rules, rollups| command.change_rules(rules, rollups),
                || {
                    *in_log = self.log_command(log, command, record)?;
                    Ok(())
                },
            ),
            Command::SetRollup { rollup, created } => {
                let request = (command, record);
                self.set_rollup_locked(log, rollup, *created, request, in_log)?;
                Ok(true)
            }
            Command::RemoveRollup { name } => {
                self.remove_rollup_locked(log, name, (command, record), in_log)?;
                Ok(true)
            }
            Command::CreateSeries { series } => {
                let results = self.describe(log, series.clone(), (command, record), in_log);
                // Those that existed already stay as they are. Only a failure to store counts.
                let mut failed = results.into_iter().filter_map(Result::err);
                match failed.find(EngineError::is_storage_failure) {
                    Some(error) => Err(error),
                    None => Ok(true),
                }
            }
            Command::FinishRound(round) => {
                *in_log = self.log_command(log, command, record)?;
                // Only what a primary sends says something new. A start finds the others in the logs itself.
                if matches!(record, Record::Given(_))
                    && let Some(end) = log.end_position()
                {
                    self.note_round(round, end.saturating_sub(1), log.number);
                }
                Ok(false)
            }
        }
    }

    /// Writes the record of a command to the log, and makes it durable. Returns whether the log has it now.
    pub fn log_command(
        &self,
        log: &mut ActiveLog,
        command: &Command,
        record: Record<'_>,
    ) -> Result<bool, EngineError> {
        self.log_commands(log, &[(command, record)])
    }

    /// Writes the records of commands to the log that are carried out together, and makes them durable in one step. Their
    /// records come from the same place. Returns whether the log has them now.
    pub fn log_commands(
        &self,
        log: &mut ActiveLog,
        commands: &[(&Command, Record<'_>)],
    ) -> Result<bool, EngineError> {
        let mut frames = Vec::with_capacity(commands.len());
        for (command, record) in commands {
            if log.is_closed && matches!(record, Record::New) {
                return Err(EngineError::Closed);
            }
            frames.push(match record {
                Record::Logged => return Ok(true),
                Record::New if self.replication.get().is_none() => return Ok(false),
                Record::New => WalFrame::with_command(&command.encode()?)?,
                Record::Given(payload) => WalFrame::from_payload(payload)?,
            });
        }
        // They are about the time before these.
        log.waiting_rounds.clear();
        self.append(log, &frames)?;
        // Even in the fast mode: the file of the change is replaced next, and the log has to have it first.
        self.sync_contents(log)?;
        let is_limit = |(command, _): &(&Command, _)| {
            !matches!(
                command,
                Command::CreateSeries { .. } | Command::FinishRound(_)
            )
        };
        if commands.iter().any(is_limit) {
            self.note_limit_change(log);
        }
        Ok(true)
    }

    /// Carries out a command again whose record is in the log, but whose file couldn't be stored. Nothing else may be
    /// written before that worked.
    ///
    /// A new log that a start put off for that begins afterwards. Until both worked, nothing else is written.
    pub fn finish_command(&self, log: &mut ActiveLog) -> Result<(), EngineError> {
        if let Some(commands) = log.unfinished.take() {
            info!(
                ?commands,
                "carrying out a change again that the log has, but not its file"
            );
            self.carry_out_again(log, commands)?;
        }
        // Until it exists, nothing is written, so that nothing goes into this log under the old term.
        if log.after_unfinished.is_new_log_due {
            self.try_replace_log(log)?;
            log.after_unfinished.is_new_log_due = false;
            self.note_limit_change(log);
        }
        log.after_unfinished.retry = None;
        Ok(())
    }

    /// Carries out the command, or the deletions that belong together, that the end of the log has. Those that failed are
    /// unfinished again. One of several that is refused is left out, so that it doesn't hold up the others.
    fn carry_out_again(
        &self,
        log: &mut ActiveLog,
        mut commands: Vec<Command>,
    ) -> Result<(), EngineError> {
        if let [command] = commands.as_slice() {
            return self.carry_out(log, command, Record::Logged).map(|_| ());
        }
        commands.retain(|command| match deletion_of(command) {
            Err(error) if is_refusal(&error) => {
                warn_of_refused(&error, command);
                false
            }
            _ => true,
        });
        let requests = commands.iter().map(|command| {
            let deletion = deletion_of(command)?;
            Ok(Request::new(command, Record::Logged, deletion))
        });
        let requests = requests.collect::<Result<Vec<_>, EngineError>>();
        let results = match requests {
            Ok(requests) if requests.is_empty() => return Ok(()),
            Ok(requests) => self.delete_group(log, &requests, &mut true),
            Err(error) => {
                log.unfinished = Some(commands);
                return Err(error);
            }
        };
        let mut failure = None;
        let mut failed = Vec::new();
        for (command, result) in commands.into_iter().zip(results) {
            if let Err(error) = result {
                failed.push(command);
                failure.get_or_insert(error);
            }
        }
        log.unfinished = (!failed.is_empty()).then_some(failed);
        failure.map_or(Ok(()), Err)
    }

    /// Carries out a command that the log has, but not its file, from the thread that synchronizes, so that a quiet
    /// server doesn't wait for the next write. After a failure, it waits a while before the next attempt.
    pub fn retry_unfinished(&self) {
        let mut log = self.lock_log();
        if !log.is_waiting()
            || log
                .after_unfinished
                .retry
                .is_some_and(|at| at > Instant::now())
        {
            return;
        }
        let is_first = log.after_unfinished.retry.is_none();
        if let Err(error) = self.finish_command(&mut log) {
            if is_first {
                warn!(%error, "failed to carry out a change again; writes wait until it works, and it is tried again");
            }
            log.after_unfinished.retry = Some(Instant::now() + UNFINISHED_RETRY);
        }
    }

    /// Carries out the last change of the last log if it is a command that the files lack, because the process ended
    /// in between. Deletions that were carried out together are the last changes together: the file lacks all of them, or
    /// none.
    pub fn finish_last_command(&self, logged: &Logged) -> Result<(), EngineError> {
        let mut log = self.lock_log();
        let payloads = if let Some(notes) = logged.get(&log.number) {
            notes.last_commands.clone()
        } else {
            let path = logs::path(&self.directory, log.number);
            Wal::last_commands(path, Command::are_joined)?
        };
        let commands = payloads.iter().map(|payload| Command::decode(payload));
        let commands = commands.collect::<Result<Vec<_>, _>>()?;
        let Some(last) = commands.last() else {
            return Ok(());
        };
        // It has no file. What it said is found together with those before it.
        if matches!(last, Command::FinishRound(_)) {
            return Ok(());
        }
        // Changing rules again changes nothing if they were stored. A deletion is carried out again only if the list
        // lacks it, because the new log that it starts would leave out the writes that came after it.
        if last.deletes() && !self.lacks_deletion_of(log.number) {
            return Ok(());
        }
        info!(
            ?commands,
            "carrying out the last change of the log, which its file lacks"
        );
        let text = commands.iter().map(command_text).collect::<Vec<_>>();
        let only = commands.first().filter(|_| commands.len() == 1).cloned();
        match (self.carry_out_again(&mut log, commands), only) {
            (Ok(()), _) => Ok(()),
            // Clients never got a success for it, and it can't ever succeed, so Nova goes on without it. Only a log
            // that an earlier build wrote can have one.
            (Err(error), Some(command)) if is_refusal(&error) => {
                log.unfinished = None;
                warn_of_refused(&error, &command);
                Ok(())
            }
            // It stays unfinished, as it does while Nova runs: writes wait for it, and it is tried again.
            (Err(error), _) if error.is_storage_failure() => {
                warn!(
                    %error,
                    change = text.join("; "),
                    "the last change of the log can't be carried out yet; writes wait until it works"
                );
                Ok(())
            }
            (Err(error), _) => Err(error),
        }
    }
}

/// How long the thread that synchronizes waits before it tries a command again that failed.
const UNFINISHED_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(10)
};

/// Tells the operator that a change of the log is left out because it can never be carried out.
fn warn_of_refused(error: &EngineError, command: &Command) {
    warn!(
        %error,
        change = command_text(command),
        "the last change of the log is refused when it is carried out again, so it is left out; give it again if it is \
         still wanted"
    );
}

/// Returns whether carrying out a command failed because it is refused, so that it can never succeed.
const fn is_refusal(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::RuleLimit
            | EngineError::InvalidRule(_)
            | EngineError::InvalidRollup(_)
            | EngineError::RollupExists(_)
            | EngineError::Index(IndexError::InvalidRegex { .. })
    )
}

fn damaged() -> EngineError {
    WalError::Corrupt("a command in the log is damaged").into()
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take(&mut self, length: usize) -> Result<&[u8], EngineError> {
        if self.0.len() < length {
            return Err(damaged());
        }
        let (taken, rest) = self.0.split_at(length);
        self.0 = rest;
        Ok(taken)
    }

    fn byte(&mut self) -> Result<u8, EngineError> {
        Ok(self.take(1)?[0])
    }

    fn number(&mut self) -> Result<i64, EngineError> {
        let bytes = self.take(8)?.try_into().map_err(|_| damaged())?;
        Ok(i64::from_le_bytes(bytes))
    }

    fn position(&mut self) -> Result<u64, EngineError> {
        Ok(self.number()?.cast_unsigned())
    }

    fn count(&mut self) -> Result<usize, EngineError> {
        let bytes = self.take(4)?.try_into().map_err(|_| damaged())?;
        let count = usize::try_from(u32::from_le_bytes(bytes)).map_err(|_| damaged())?;
        // Each item takes at least a byte, so a damaged count can't make anything large.
        if count > self.0.len() {
            return Err(damaged());
        }
        Ok(count)
    }

    fn text(&mut self) -> Result<String, EngineError> {
        let length = self.count()?;
        let text = std::str::from_utf8(self.take(length)?).map_err(|_| damaged())?;
        Ok(text.to_owned())
    }

    fn parsed<T: std::str::FromStr>(&mut self) -> Result<T, EngineError> {
        self.text()?.parse().map_err(|_| damaged())
    }

    fn key(&mut self) -> Result<SeriesKey, EngineError> {
        let metric = self.text()?;
        let count = self.count()?;
        let mut labels = Vec::with_capacity(count);
        for _ in 0..count {
            labels.push((self.text()?, self.text()?));
        }
        let labels: Vec<_> = labels
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        SeriesKey::from_stored(&metric, &labels).map_err(|_| damaged())
    }

    fn retention(&mut self) -> Result<Retention, EngineError> {
        Ok(Retention::from_millis(self.number()?.cast_unsigned()))
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn byte(&mut self, byte: u8) {
        self.0.push(byte);
    }

    fn number(&mut self, number: i64) {
        self.0.extend_from_slice(&number.to_le_bytes());
    }

    fn position(&mut self, position: u64) {
        self.number(position.cast_signed());
    }

    fn count(&mut self, count: usize) {
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        self.0.extend_from_slice(&count.to_le_bytes());
    }

    fn text(&mut self, text: &str) {
        self.count(text.len());
        self.0.extend_from_slice(text.as_bytes());
    }

    fn key(&mut self, key: &SeriesKey) {
        self.text(key.metric.as_str());
        self.count(key.labels.len());
        for (name, value) in key.labels.iter() {
            self.text(name);
            self.text(value);
        }
    }

    fn retention(&mut self, retention: Retention) {
        let millis = retention.millis().map_or(0, std::num::NonZeroU64::get);
        self.number(millis.cast_signed());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_come_back_as_they_were() {
        let commands = [
            Command::DeleteSeries {
                series: "cpu{host=\"a\"}".parse().unwrap(),
                start: -5,
                end: i64::MAX,
            },
            Command::DeleteMatching {
                selector: "cpu{host=~\"a.*\"}".parse().unwrap(),
                start: 1,
                end: 2,
            },
            Command::SetRetention {
                selector: "cpu".parse().unwrap(),
                retention: Retention::from_millis(60_000),
            },
            Command::SetRetention {
                selector: "cpu".parse().unwrap(),
                retention: Retention::FOREVER,
            },
            Command::RemoveRetention {
                selector: "cpu{host=\"a\"}".parse().unwrap(),
            },
            Command::SetRollup {
                rollup: Rollup {
                    name: "cpu:1m".into(),
                    selector: "cpu{host=\"a\"}".parse().unwrap(),
                    width_ms: 60_000,
                    functions: RollupFunctions::MIN.with(RollupFunctions::COUNT),
                    retention: Retention::from_millis(86_400_000),
                    output: RollupOutput::Named,
                },
                created: -7,
            },
            Command::SetRollup {
                rollup: Rollup::into_series(
                    &"cpu{host=\"a\"}".parse().unwrap(),
                    &"cpu_avg".parse().unwrap(),
                    RollupFunctions::AVG,
                    60_000,
                    Retention::FOREVER,
                ),
                created: 3,
            },
            Command::RemoveRollup {
                name: "cpu:1m".into(),
            },
            Command::CreateSeries {
                series: vec![
                    (
                        "cpu{host=\"a\"}".parse().unwrap(),
                        Description {
                            retention: Some(Retention::FOREVER),
                            labels: vec![("team".into(), "web".into())],
                        },
                    ),
                    ("mem".parse().unwrap(), Description::default()),
                ],
            },
            Command::FinishRound(FinishedRound {
                name: "cpu:1m".into(),
                set_at: 3,
                covered: u64::MAX,
                complete: -7,
                frozen: i64::MIN,
                is_settled: true,
            }),
        ];
        for command in commands {
            let bytes = command.encode().unwrap();
            assert_eq!(Command::decode(&bytes).unwrap(), command);
            assert_eq!(command.deletes(), bytes[0] <= DELETE_MATCHING);
            // Every part counts: nothing may be missing, and nothing may follow.
            for end in 0..bytes.len() {
                assert_eq!(
                    Command::decode(&bytes[..end]).unwrap_err().code(),
                    "CORRUPT"
                );
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert_eq!(Command::decode(&longer).unwrap_err().code(), "CORRUPT");
        }
    }

    /// A rule between two of the longest keys that can be stored, with the most labels, fits into one record.
    #[test]
    fn a_rule_between_the_longest_keys_fits_into_a_record() {
        use nova_types::{MAX_STORED_LABELS, MAX_STORED_SERIES_BYTES, STORED_LABEL_BYTES};

        let longest = |metric: &str| {
            let names: Vec<_> = (0..MAX_STORED_LABELS)
                .map(|at| format!("n\"{at:03}"))
                .collect();
            let name_bytes: usize = names
                .iter()
                .map(|name| name.len() + STORED_LABEL_BYTES)
                .sum();
            let room = MAX_STORED_SERIES_BYTES - metric.len() - name_bytes;
            let each = room / names.len();
            let values = names.iter().enumerate().map(|(at, name)| {
                let extra = if at == 0 { room % names.len() } else { 0 };
                (name.as_str(), "\"".repeat(each + extra))
            });
            let values: Vec<_> = values.collect();
            let labels: Vec<_> = values
                .iter()
                .map(|(name, value)| (*name, value.as_str()))
                .collect();
            SeriesKey::from_stored(metric, &labels).unwrap()
        };
        let (source, destination) = (longest("cpu"), longest("cpu_min"));
        let command = Command::SetRollup {
            rollup: Rollup::into_series(
                &source,
                &destination,
                RollupFunctions::AVG,
                60_000,
                Retention::FOREVER,
            ),
            created: i64::MIN,
        };
        assert!(destination.to_string().len() > 2 * 12_000);
        let bytes = command.encode().unwrap();
        WalFrame::with_command(&bytes).unwrap();
        assert_eq!(Command::decode(&bytes).unwrap(), command);
    }

    /// `DELETE MATCHING` of earlier builds took names of labels that aren't plain without quotes, and logged them so.
    #[test]
    fn logged_selectors_with_names_without_quotes_are_read() {
        let mut writer = Writer(Vec::new());
        writer.byte(DELETE_MATCHING);
        writer.text("cpu{!my-host}");
        writer.number(1);
        writer.number(2);
        let command = Command::decode(&writer.0).unwrap();
        let quoted = Command::DeleteMatching {
            selector: Selector::from_client(r#"cpu{!"my-host"}"#).unwrap(),
            start: 1,
            end: 2,
        };
        assert_eq!(command, quoted);
        assert_eq!(Command::decode(&quoted.encode().unwrap()).unwrap(), quoted);
    }

    /// A replica of an older version stops at the first record of a kind of command that it doesn't know. A primary
    /// refuses such replicas at once only if `NEWEST_RECORD` of the server's replication is raised with the new kind,
    /// so this list changes only together with it.
    #[test]
    fn every_kind_of_command_is_known_to_replication() {
        let known: Vec<u8> = (0..=u8::MAX)
            .filter(|&kind| {
                !matches!(
                    Command::decode(&[kind]),
                    Err(EngineError::Wal(WalError::UnsupportedRecord))
                )
            })
            .collect();
        assert_eq!(
            known,
            (1..=9).collect::<Vec<u8>>(),
            "a new kind of command needs NEWEST_RECORD in crates/server/src/replication/mod.rs raised, since older \
             replicas stop at its first record; raise it, then add the kind here"
        );
    }

    #[test]
    fn unknown_or_invalid_commands_are_refused() {
        assert!(matches!(
            Command::decode(&[10]),
            Err(EngineError::Wal(WalError::UnsupportedRecord))
        ));
        let mut bytes = vec![REMOVE_RETENTION];
        bytes.extend_from_slice(&3_u32.to_le_bytes());
        bytes.extend_from_slice(b"{{{");
        assert_eq!(Command::decode(&bytes).unwrap_err().code(), "CORRUPT");
        let mut bytes = vec![REMOVE_RETENTION];
        bytes.extend_from_slice(&2_u32.to_le_bytes());
        bytes.extend_from_slice(&[0xFF, 0xFE]);
        assert_eq!(Command::decode(&bytes).unwrap_err().code(), "CORRUPT");
    }
}

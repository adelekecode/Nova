//! Whether points of a database can be missing, as Nova says in its status.
//!
//! A damaged database runs, and answers with what is left. So its owner only hears of it here, and its backups say
//! which of them are from before that.

use uuid::Uuid;

use crate::{App, time};

/// What Nova counts in `INFO` if it lost anything: logs with writes that can be missing, segments and blocks that can't
/// be read, and the points in those.
const SIGNS: [&str; 4] = [
    "damaged_logs",
    "segments_unusable",
    "gaps",
    "points_missing",
];

/// Returns `None` if the status doesn't tell. That must never pass for a whole database.
pub fn is_in(status: &[(String, String)]) -> Option<bool> {
    let counts = SIGNS.map(|sign| {
        let (_, count) = status.iter().find(|(name, _)| name == sign)?;
        count.parse::<u64>().ok()
    });
    if counts.iter().flatten().any(|count| *count > 0) {
        return Some(true);
    }
    counts.iter().all(Option::is_some).then_some(false)
}

/// Remembers since when databases are damaged, and forgets it for those that aren't anymore.
pub async fn note(app: &App, damaged: &[Uuid], whole: &[Uuid]) -> anyhow::Result<()> {
    let client = app.postgres.get().await?;
    let query = "UPDATE databases
                 SET damaged_since = CASE WHEN id = ANY($1) THEN to_timestamp($3::bigint / 1000.0) END
                 WHERE (id = ANY($1) AND damaged_since IS NULL) OR (id = ANY($2) AND damaged_since IS NOT NULL)";
    client
        .execute(query, &[&damaged, &whole, &time::now()])
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_in;

    #[test]
    fn only_what_is_lost_counts_as_damage() {
        let status = |facts: &[(&str, &str)]| {
            let facts = facts.iter();
            facts
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect::<Vec<_>>()
        };
        let whole = super::SIGNS.map(|sign| (sign, "0"));
        assert_eq!(is_in(&status(&whole)), Some(false));
        for sign in super::SIGNS {
            let damaged = whole.map(|(name, count)| (name, if name == sign { "1" } else { count }));
            assert_eq!(is_in(&status(&damaged)), Some(true), "{sign}");
        }
        // One that says less than all of it isn't known to be whole.
        assert_eq!(is_in(&status(&whole[1..])), None);
        assert_eq!(is_in(&status(&[("points", "7")])), None);
        assert_eq!(is_in(&status(&[("gaps", "2")])), Some(true));
    }
}

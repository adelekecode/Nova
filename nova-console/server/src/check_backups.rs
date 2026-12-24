//! `nova-console check-backups`: tries everything that backups need of the storage, with a file of its own. It needs no
//! server and no Postgres, and doesn't look at any database.

use std::{fs, path::Path, time::Duration};

use anyhow::{Context, bail, ensure};
use uuid::Uuid;

use crate::{
    backup::{self, Backups, blocking},
    config, time,
};

/// Below `backups/`, as the rules of the bucket are only for that. Databases have folders named by their ids, so none of
/// them ever lists this one.
const FOLDER: &str = "backups/check/";
/// More than is encrypted in one part, so that the parts are tried as well.
const BYTES: usize = 200_000;
/// For each step. The file is small, so whatever takes longer doesn't answer.
const PATIENCE: Duration = Duration::from_secs(60);

pub async fn by_hand(arguments: &[String]) -> anyhow::Result<()> {
    ensure!(arguments.is_empty(), "use: nova-console check-backups");
    let backups = Backups::load(config::setting)?.context("BACKUP_URL is not set")?;
    let work = std::env::temp_dir().join(format!("nova-check-backups-{}", Uuid::new_v4()));
    fs::create_dir(&work).with_context(|| format!("can't make {}", work.display()))?;
    let result = check(&backups, &work).await;
    backup::remove(&work)?;
    result
}

async fn check(backups: &Backups, work: &Path) -> anyhow::Result<()> {
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .build()?;
    let http = &http;
    let (source, packed) = (work.join("source"), work.join("packed"));
    // Nothing that repeats, or compression would leave next to nothing of it.
    let mut content = vec![0; BYTES];
    getrandom::fill(&mut content).map_err(|error| anyhow::anyhow!("no random numbers: {error}"))?;
    fs::create_dir(&source)?;
    fs::write(source.join("test"), &content)?;
    let (from, to, key) = (source, packed.clone(), backups.key);
    blocking(move || backup::pack(&from, &to, &key)).await?;
    let bytes = fs::metadata(&packed)?.len();

    println!(
        "Checking the bucket {} with a small test file.",
        backups.bucket
    );
    // The rules of the bucket keep anybody from replacing a file, so each check needs names of its own.
    let name = format!(
        "{}-{}",
        backup::stamp(time::now()),
        &Uuid::new_v4().to_string()[..8]
    );
    let (first, second) = (format!("{name}.nbk"), format!("{name}.copy.nbk"));
    let (stored, copied) = (format!("{FOLDER}{first}"), format!("{FOLDER}{second}"));

    let what = format!("store an encrypted file of {bytes} bytes as {stored}");
    if !step(&what, backup::upload(http, backups, &stored, &packed)).await {
        bail!(
            "nothing else was tried, as all of it needs that file. No backup can be made like this"
        );
    }
    let what = format!("copy it in the storage to {copied}");
    let is_copied = step(&what, backup::copy(http, backups, &stored, &copied)).await;
    let (expected, which) = if is_copied {
        (vec![&first, &second], "the copy")
    } else {
        (vec![&first], "the file")
    };
    let listed = step("list what is there", async {
        let found = backup::list_folder(http, backups, FOLDER).await;
        let found = found.map_err(|trouble| anyhow::anyhow!("{trouble}"))?;
        for name in &expected {
            let size = found.iter().find(|(found, _)| found == *name);
            let (_, size) = size.with_context(|| format!("{name} isn't in the list"))?;
            ensure!(*size == bytes, "{name} has {size} bytes in the list");
        }
        Ok(())
    });
    let is_listed = listed.await;
    let (fetched, unpacked) = (work.join("fetched"), work.join("unpacked"));
    let name = if is_copied { &copied } else { &stored };
    let is_fetched = step(&format!("download {which}"), async {
        let answer = backup::download(http, backups, name, &fetched).await?;
        answer.map_err(|trouble| anyhow::anyhow!("{trouble}"))
    })
    .await;
    let is_same = is_fetched
        && step(&format!("decrypt {which} and compare it"), async {
            let (from, to, key) = (fetched.clone(), unpacked.clone(), backups.key);
            blocking(move || backup::unpack(&from, &to, &key)).await?;
            let found = fs::read(unpacked.join("test"))?;
            ensure!(found == content, "it isn't what was stored");
            Ok(())
        })
        .await;

    println!(
        "{} in the storage until the rules of the bucket delete {}. This command can't see these rules.",
        if is_copied {
            "Both files stay"
        } else {
            "The file stays"
        },
        if is_copied { "them" } else { "it" },
    );
    ensure!(
        is_copied && is_listed && is_same,
        "the storage can't do all that backups need"
    );
    println!("Everything that backups need of the storage works.");
    Ok(())
}

/// Says whether a step worked, or why not. No error in here has a key in it.
async fn step<T>(what: &str, work: impl Future<Output = anyhow::Result<T>>) -> bool {
    let result = match tokio::time::timeout(PATIENCE, work).await {
        Ok(result) => result.map(drop),
        Err(_) => Err(anyhow::anyhow!("no answer within {PATIENCE:?}")),
    };
    match &result {
        Ok(()) => println!("  ok      {what}"),
        Err(error) => println!("  FAILED  {what}: {error:#}"),
    }
    result.is_ok()
}

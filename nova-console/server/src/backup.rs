//! Nightly backups of every database to Cloudflare R2, or any storage that speaks S3.
//!
//! Each database stops for the seconds it takes to copy its folder, so that the copy is whole. The copy is packed,
//! compressed, and encrypted here, so the storage only ever holds what nobody can read without the key. This server
//! never deletes a backup: rules of the bucket keep each one for a week, and delete it afterwards.

use std::{
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use base64::{Engine, prelude::BASE64_STANDARD};
use chacha20poly1305::{
    KeyInit, XChaCha20Poly1305,
    aead::stream::{DecryptorBE32, EncryptorBE32},
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use hmac::{Hmac, Mac};
use reqwest::{Method, header::CONTENT_LENGTH};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use url::Url;
use uuid::Uuid;

use crate::{
    App,
    instances::SYSTEM,
    time::{self, DAY, HOUR},
};

/// The beginning of every backup, so that a wrong file is recognized.
const MAGIC: &[u8; 8] = b"NOVABAK1";
/// Bytes that are encrypted together. Each part can be checked on its own, so a backup of any size needs little memory.
const PART: usize = 64 * 1024;
/// What encryption adds to each part.
const TAG: usize = 16;
/// The nonce of XChaCha20, without the bytes that count the parts.
const NONCE: usize = 19;
/// Large databases take a while to send.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);

pub struct Backups {
    /// Such as `https://<account>.r2.cloudflarestorage.com`.
    url: Url,
    bucket: String,
    access_key_id: String,
    secret_access_key: String,
    key: [u8; 32],
    /// Of the day, in UTC.
    hour: i64,
}

impl Backups {
    /// `None` without `BACKUP_URL`. Then nothing is backed up.
    pub fn load(setting: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let Some(url) = setting("BACKUP_URL") else {
            return Ok(None);
        };
        let needed = |name: &str| {
            setting(name).with_context(|| format!("BACKUP_URL is set, so {name} has to be"))
        };
        let bucket = needed("BACKUP_BUCKET")?;
        if !bucket
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            bail!("BACKUP_BUCKET can only have small letters, digits, and dashes");
        }
        let key = BASE64_STANDARD
            .decode(needed("BACKUP_KEY")?.trim())
            .ok()
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .context(
                "BACKUP_KEY has to be 32 bytes in base64, as `openssl rand -base64 32` makes them",
            )?;
        let hour = match setting("BACKUP_HOUR") {
            Some(hour) => hour
                .trim()
                .parse()
                .ok()
                .filter(|hour| (0..24).contains(hour)),
            None => Some(3),
        };
        Ok(Some(Self {
            url: url.trim().parse().context("BACKUP_URL is not an address")?,
            bucket,
            access_key_id: needed("BACKUP_ACCESS_KEY_ID")?.trim().to_owned(),
            secret_access_key: needed("BACKUP_SECRET_ACCESS_KEY")?.trim().to_owned(),
            key,
            hour: hour.context("BACKUP_HOUR is a whole number from 0 to 23")?,
        }))
    }

    fn name(database: Uuid, stamp: &str) -> String {
        format!("backups/{database}/{stamp}.nbk")
    }
}

/// Backs up every database each night, one after the other.
pub async fn keep(app: Arc<App>) {
    let Some(backups) = &app.config.backups else {
        info!("nothing is backed up: BACKUP_URL is not set");
        return;
    };
    loop {
        let wait = until(backups.hour, time::now());
        tokio::time::sleep(Duration::from_millis(wait.unsigned_abs())).await;
        let databases = app.cache.databases();
        let (mut done, mut failed) = (0, 0);
        for database in databases.into_iter().filter(|id| *id != SYSTEM) {
            match back_up(&app, backups, database).await {
                Ok(Some(bytes)) => {
                    done += 1;
                    info!(%database, bytes, "backed up");
                }
                Ok(None) => {}
                Err(error) => {
                    failed += 1;
                    warn!(%database, error = format!("{error:#}"), "a database wasn't backed up");
                }
            }
        }
        info!(done, failed, "the backups of tonight are finished");
    }
}

/// Milliseconds until `hour` o'clock in UTC, always ahead.
fn until(hour: i64, now: i64) -> i64 {
    let today = now.div_euclid(DAY) * DAY + hour * HOUR;
    if today > now {
        today - now
    } else {
        today + DAY - now
    }
}

/// Returns the size of the backup, or `None` for a database without files yet.
async fn back_up(app: &App, backups: &Backups, database: Uuid) -> anyhow::Result<Option<u64>> {
    let staging = app.instances.root().join(".backups");
    let copy = staging.join(database.to_string());
    let packed = staging.join(format!("{database}.nbk"));
    let result = async {
        let target = copy.clone();
        let copied = app
            .instances
            .while_still(database, async |folder| {
                let folder = folder.to_owned();
                blocking(move || {
                    remove(&target)?;
                    if !folder.is_dir() {
                        return Ok(false);
                    }
                    copy_folder(&folder, &target)?;
                    Ok(true)
                })
                .await
            })
            .await?;
        if !copied {
            return Ok(None);
        }
        let (from, to, key) = (copy.clone(), packed.clone(), backups.key);
        blocking(move || pack(&from, &to, &key)).await?;
        let stamp = stamp(time::now());
        let bytes = upload(
            &app.http,
            backups,
            &Backups::name(database, &stamp),
            &packed,
        )
        .await?;
        Ok(Some(bytes))
    }
    .await;
    // Whatever happened, the copies don't stay.
    let (copy, packed) = (copy.clone(), packed.clone());
    let _ = blocking(move || {
        remove(&copy)?;
        remove(&packed)
    })
    .await;
    result
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

fn remove(path: &Path) -> anyhow::Result<()> {
    let removed = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn copy_folder(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_folder(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Packs a folder into one encrypted file: the magic bytes, the nonce, and then the encrypted parts of a `.tar.gz`.
fn pack(folder: &Path, to: &Path, key: &[u8; 32]) -> anyhow::Result<()> {
    let mut file = BufWriter::new(File::create(to)?);
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).map_err(|error| anyhow::anyhow!("no random numbers: {error}"))?;
    file.write_all(MAGIC)?;
    file.write_all(&nonce)?;
    let encryptor = EncryptorBE32::from_aead(XChaCha20Poly1305::new(key.into()), (&nonce).into());
    let sealing = Sealing {
        encryptor: Some(encryptor),
        buffer: Vec::with_capacity(PART),
        out: file,
    };
    let mut archive = tar::Builder::new(GzEncoder::new(sealing, Compression::default()));
    archive.follow_symlinks(false);
    archive.append_dir_all(".", folder)?;
    let sealing = archive.into_inner()?.finish()?;
    let file = sealing.finish()?;
    file.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()?;
    Ok(())
}

/// Unpacks what `pack` made into a folder that doesn't exist yet.
fn unpack(from: &Path, folder: &Path, key: &[u8; 32]) -> anyhow::Result<()> {
    let mut file = BufReader::new(File::open(from)?);
    let mut magic = [0; MAGIC.len()];
    let mut nonce = [0; NONCE];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        bail!("{} is not a backup of Nova", from.display());
    }
    file.read_exact(&mut nonce)?;
    let decryptor = DecryptorBE32::from_aead(XChaCha20Poly1305::new(key.into()), (&nonce).into());
    let opening = Opening {
        decryptor: Some(decryptor),
        input: file,
        plain: Vec::new(),
        at: 0,
        ahead: None,
    };
    fs::create_dir(folder)?;
    // It refuses names that would leave the folder.
    tar::Archive::new(GzDecoder::new(opening)).unpack(folder)?;
    Ok(())
}

/// Encrypts what is written to it, part by part.
struct Sealing<W: Write> {
    encryptor: Option<EncryptorBE32<XChaCha20Poly1305>>,
    buffer: Vec<u8>,
    out: W,
}

impl<W: Write> Sealing<W> {
    /// The last part is encrypted differently, so that a backup that was cut short is noticed.
    fn finish(mut self) -> io::Result<W> {
        let encryptor = self.encryptor.take().ok_or_else(broken)?;
        let sealed = encryptor
            .encrypt_last(self.buffer.as_slice())
            .map_err(|_| broken())?;
        self.out.write_all(&sealed)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealing<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut rest = data;
        while !rest.is_empty() {
            // A full part is only encrypted once more follows, as it could be the last.
            if self.buffer.len() == PART {
                let encryptor = self.encryptor.as_mut().ok_or_else(broken)?;
                let sealed = encryptor
                    .encrypt_next(self.buffer.as_slice())
                    .map_err(|_| broken())?;
                self.out.write_all(&sealed)?;
                self.buffer.clear();
            }
            let taken = (PART - self.buffer.len()).min(rest.len());
            self.buffer.extend_from_slice(&rest[..taken]);
            rest = &rest[taken..];
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Decrypts what is read from it, and fails for anything that was changed, cut short, or encrypted with another key.
struct Opening<R: Read> {
    decryptor: Option<DecryptorBE32<XChaCha20Poly1305>>,
    input: R,
    plain: Vec<u8>,
    at: usize,
    /// The next encrypted part. Only once it is read is it known whether the one before was the last.
    ahead: Option<Vec<u8>>,
}

impl<R: Read> Opening<R> {
    fn next_part(&mut self) -> io::Result<Vec<u8>> {
        let mut part = vec![0; PART + TAG];
        let mut filled = 0;
        while filled < part.len() {
            match self.input.read(&mut part[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        part.truncate(filled);
        Ok(part)
    }

    /// Returns false at the end.
    fn refill(&mut self) -> io::Result<bool> {
        if self.decryptor.is_none() {
            return Ok(false);
        }
        let current = match self.ahead.take() {
            Some(part) => part,
            None => self.next_part()?,
        };
        let next = self.next_part()?;
        let wrong = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "the backup was changed or needs another key",
            )
        };
        self.plain = if next.is_empty() {
            let decryptor = self.decryptor.take().ok_or_else(broken)?;
            decryptor
                .decrypt_last(current.as_slice())
                .map_err(|_| wrong())?
        } else {
            let decryptor = self.decryptor.as_mut().ok_or_else(broken)?;
            self.ahead = Some(next);
            decryptor
                .decrypt_next(current.as_slice())
                .map_err(|_| wrong())?
        };
        self.at = 0;
        Ok(true)
    }
}

impl<R: Read> Read for Opening<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            if !self.refill()? {
                return Ok(0);
            }
        }
        let taken = (self.plain.len() - self.at).min(out.len());
        out[..taken].copy_from_slice(&self.plain[self.at..self.at + taken]);
        self.at += taken;
        Ok(taken)
    }
}

fn broken() -> io::Error {
    io::Error::other("encryption failed")
}

/// Sends a file and returns its size.
async fn upload(
    http: &reqwest::Client,
    backups: &Backups,
    name: &str,
    file: &Path,
) -> anyhow::Result<u64> {
    let bytes = tokio::fs::metadata(file).await?.len();
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::open(file).await?);
    let (url, headers) = sign(backups, &Method::PUT, name, time::now())?;
    let response = http
        .put(url)
        .headers(headers)
        .header(CONTENT_LENGTH, bytes)
        .body(reqwest::Body::wrap_stream(stream))
        .timeout(TRANSFER_TIMEOUT)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        bail!(
            "the storage answered {status}: {}",
            response.text().await.unwrap_or_default()
        );
    }
    Ok(bytes)
}

async fn download(
    http: &reqwest::Client,
    backups: &Backups,
    name: &str,
    file: &Path,
) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let (url, headers) = sign(backups, &Method::GET, name, time::now())?;
    let mut response = http
        .get(url)
        .headers(headers)
        .timeout(TRANSFER_TIMEOUT)
        .send()
        .await?;
    if !response.status().is_success() {
        let status = response.status();
        bail!(
            "the storage answered {status} for {name}: {}",
            response.text().await.unwrap_or_default()
        );
    }
    let mut out = tokio::fs::File::create(file).await?;
    while let Some(chunk) = response.chunk().await? {
        out.write_all(&chunk).await?;
    }
    out.sync_all().await?;
    Ok(())
}

/// Signs a request as S3 expects it, with AWS's signature version 4. R2's region is always `auto`. The content is
/// not part of the signature, so that it can be sent while it is read.
fn sign(
    backups: &Backups,
    method: &Method,
    name: &str,
    now: i64,
) -> anyhow::Result<(Url, reqwest::header::HeaderMap)> {
    let host = match (backups.url.host_str(), backups.url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        (None, _) => bail!("BACKUP_URL has no host"),
    };
    let path = format!("/{}/{name}", backups.bucket);
    let url = backups.url.join(&path)?;
    let (date, day) = (amz_date(now), &amz_date(now)[..8]);
    let canonical = format!(
        "{method}\n{path}\n\nhost:{host}\nx-amz-content-sha256:UNSIGNED-PAYLOAD\nx-amz-date:{date}\n\n\
         host;x-amz-content-sha256;x-amz-date\nUNSIGNED-PAYLOAD"
    );
    let scope = format!("{day}/auto/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical))
    );
    let mut key = format!("AWS4{}", backups.secret_access_key).into_bytes();
    for part in [day, "auto", "s3", "aws4_request"] {
        key = hmac(&key, part)?;
    }
    let signature = hex(&hmac(&key, &to_sign)?);
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
         Signature={signature}",
        backups.access_key_id
    );
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-amz-date", date.parse()?);
    headers.insert("x-amz-content-sha256", "UNSIGNED-PAYLOAD".parse()?);
    headers.insert(reqwest::header::AUTHORIZATION, authorization.parse()?);
    Ok((url, headers))
}

fn hmac(key: &[u8], text: &str) -> anyhow::Result<Vec<u8>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)?;
    mac.update(text.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Year, month, day, hour, minute, and second in UTC.
fn utc(ms: i64) -> [i64; 6] {
    // Howard Hinnant's `civil_from_days`.
    let (days, seconds) = (ms.div_euclid(DAY), ms.rem_euclid(DAY) / 1000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let of_era = z - era * 146_097;
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * of_year + 2) / 153;
    let day = of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    [
        year,
        month,
        day,
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
    ]
}

/// Such as `20261215T030000Z`.
fn amz_date(ms: i64) -> String {
    let [year, month, day, hour, minute, second] = utc(ms);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Such as `2026-12-15T03-00-00Z`, which sorts by time and needs no escaping in an address.
fn stamp(ms: i64) -> String {
    let [year, month, day, hour, minute, second] = utc(ms);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}Z")
}

/// `nova-console restore <database> <backup>`: puts a backup in place of a database. The console has to be stopped,
/// and keeps the database as it was next to it.
pub async fn restore(arguments: &[String]) -> anyhow::Result<()> {
    let [database, backup] = arguments else {
        bail!(
            "use: nova-console restore <database> <backup>, such as \
             nova-console restore 1d3514ef-09fc-45b2-b5ed-5194dcc86139 2026-12-15T03-00-00Z"
        );
    };
    let database: Uuid = database
        .parse()
        .context("the database is named by its id")?;
    let config = crate::config::Config::load()?;
    let backups = config
        .backups
        .as_ref()
        .context("BACKUP_URL is not set, so there are no backups")?;
    let stamp = backup
        .trim_end_matches(".nbk")
        .rsplit('/')
        .next()
        .unwrap_or(backup);
    let name = Backups::name(database, stamp);
    let root = &config.data_dir;
    let staging = root.join(".backups");
    fs::create_dir_all(&staging)?;
    let packed = staging.join(format!("{database}.restore.nbk"));
    let unpacked = staging.join(format!("{database}.restore"));
    remove(&unpacked)?;
    let http = reqwest::Client::builder()
        .user_agent("nova-console")
        .build()?;
    println!("Downloading {name}");
    download(&http, backups, &name, &packed).await?;
    println!("Decrypting and unpacking");
    let (from, to, key) = (packed.clone(), unpacked.clone(), backups.key);
    let unpacked_result = blocking(move || unpack(&from, &to, &key)).await;
    remove(&packed)?;
    unpacked_result?;
    let target: PathBuf = root.join(database.to_string());
    if target.exists() {
        let kept = root.join(format!("{database}.before-{}", self::stamp(time::now())));
        fs::rename(&target, &kept)?;
        println!("The database as it was is in {}", kept.display());
    }
    fs::rename(&unpacked, &target)?;
    println!("Restored. Start the console again.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("nova-backup-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    /// Sends a backup to the real storage and reads it back, with the settings in `nova-console/deploy/.env`:
    /// `cargo test real_storage -- --ignored --nocapture`. It leaves the file under `checks/`, which no lock holds.
    #[tokio::test]
    #[ignore = "needs the BACKUP_ settings and the internet"]
    async fn real_storage() {
        let _ = dotenvy::from_path("../deploy/.env");
        let setting = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        };
        let backups = Backups::load(setting).unwrap().expect("BACKUP_URL is set");
        let source = folder("real-source");
        let large: Vec<u8> = (0..3 * PART + 17)
            .map(|index| (index * 13 % 251) as u8)
            .collect();
        fs::write(source.join("segment"), &large).unwrap();
        let work = folder("real-work");
        let (packed, fetched, back) = (
            work.join("up.nbk"),
            work.join("down.nbk"),
            work.join("back"),
        );
        pack(&source, &packed, &backups.key).unwrap();
        let name = format!("checks/server-test-{}.nbk", Uuid::new_v4());
        let http = reqwest::Client::new();
        let bytes = upload(&http, &backups, &name, &packed).await.unwrap();
        download(&http, &backups, &name, &fetched).await.unwrap();
        assert_eq!(fs::read(&fetched).unwrap(), fs::read(&packed).unwrap());
        unpack(&fetched, &back, &backups.key).unwrap();
        assert_eq!(fs::read(back.join("segment")).unwrap(), large);
        println!("stored and read back {bytes} bytes as {name}");
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn times_are_written_in_utc() {
        assert_eq!(stamp(1_797_287_400_000), "2026-12-14T22-30-00Z");
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(951_782_400_000), "20000229T000000Z");
    }

    #[test]
    fn the_next_backup_is_always_ahead() {
        let three = 3 * HOUR;
        assert_eq!(until(3, 0), three);
        assert_eq!(until(3, three), DAY);
        assert_eq!(until(3, three + 1), DAY - 1);
    }

    #[test]
    fn a_folder_comes_back_as_it_was() {
        let source = folder("source");
        fs::create_dir(source.join("segments")).unwrap();
        // Exactly two parts and one more byte, so that the last part is short.
        let large: Vec<u8> = (0..2 * PART + 1)
            .map(|index| (index * 7 % 251) as u8)
            .collect();
        fs::write(source.join("segments/one"), &large).unwrap();
        fs::write(source.join("RULES"), b"").unwrap();
        let work = folder("work");
        let (packed, back) = (work.join("packed.nbk"), work.join("back"));
        let key = [7; 32];
        pack(&source, &packed, &key).unwrap();
        unpack(&packed, &back, &key).unwrap();
        assert_eq!(fs::read(back.join("segments/one")).unwrap(), large);
        assert!(back.join("RULES").exists());

        // Another key, or a changed byte, opens nothing.
        assert!(unpack(&packed, &work.join("wrong-key"), &[8; 32]).is_err());
        let mut changed = fs::read(&packed).unwrap();
        let middle = changed.len() / 2;
        changed[middle] ^= 1;
        fs::write(&packed, &changed).unwrap();
        assert!(unpack(&packed, &work.join("changed"), &key).is_err());
        let _ = fs::remove_dir_all(source);
        let _ = fs::remove_dir_all(work);
    }

    #[test]
    fn parts_of_every_size_are_sealed_and_opened() {
        for size in [0, 1, PART - 1, PART, PART + 1, 3 * PART] {
            let plain: Vec<u8> = (0..size).map(|index| (index % 256) as u8).collect();
            let encryptor = EncryptorBE32::from_aead(
                XChaCha20Poly1305::new(&[1; 32].into()),
                (&[2; NONCE]).into(),
            );
            let mut sealing = Sealing {
                encryptor: Some(encryptor),
                buffer: Vec::new(),
                out: Vec::new(),
            };
            sealing.write_all(&plain).unwrap();
            let sealed = sealing.finish().unwrap();
            let decryptor = DecryptorBE32::from_aead(
                XChaCha20Poly1305::new(&[1; 32].into()),
                (&[2; NONCE]).into(),
            );
            let mut opening = Opening {
                decryptor: Some(decryptor),
                input: sealed.as_slice(),
                plain: Vec::new(),
                at: 0,
                ahead: None,
            };
            let mut back = Vec::new();
            opening.read_to_end(&mut back).unwrap();
            assert_eq!(back, plain, "{size} bytes");
        }
    }

    #[test]
    fn a_backup_cut_short_is_noticed() {
        let plain = vec![5; 2 * PART];
        let encryptor = EncryptorBE32::from_aead(
            XChaCha20Poly1305::new(&[1; 32].into()),
            (&[2; NONCE]).into(),
        );
        let mut sealing = Sealing {
            encryptor: Some(encryptor),
            buffer: Vec::new(),
            out: Vec::new(),
        };
        sealing.write_all(&plain).unwrap();
        let sealed = sealing.finish().unwrap();
        let decryptor = DecryptorBE32::from_aead(
            XChaCha20Poly1305::new(&[1; 32].into()),
            (&[2; NONCE]).into(),
        );
        let mut opening = Opening {
            decryptor: Some(decryptor),
            input: &sealed[..PART + TAG],
            plain: Vec::new(),
            at: 0,
            ahead: None,
        };
        assert!(opening.read_to_end(&mut Vec::new()).is_err());
    }
}

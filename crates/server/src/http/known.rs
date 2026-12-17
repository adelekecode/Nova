//! Series that recent requests named, so that their names aren't read and checked again for every request.
//!
//! Clients send the same series over and over, and reading a name, putting its labels in order, and checking that its
//! points can be written took more time than anything else in a write.

use std::{
    collections::HashMap,
    fmt::Write as _,
    hash::{BuildHasher, BuildHasherDefault},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use nova_engine::{PreparedWrite, SeriesHint};
use nova_protocol::ParseError;
use nova_types::{IdHasher, SeriesKey};

use crate::commands::Refusal;

/// Lookups of different names rarely wait for each other.
const SHARDS: usize = 64;
/// What an entry takes next to its text, at most: its place in a table and what it shares.
const ENTRY_BYTES: usize = 96;

/// A series that a request named.
#[derive(Debug)]
pub struct Known {
    /// Its name as Nova writes it, with the labels in order.
    pub name: Box<str>,
    pub key: SeriesKey,
    /// How many bytes of a record one of its points takes.
    pub size: u32,
    /// Where it was found the last time that it was written.
    pub hint: Arc<SeriesHint>,
}

impl Known {
    /// Reads a series from the text of a request. Fails if no point of it can be stored.
    pub fn read(text: &str) -> Result<Self, Refusal> {
        let key: SeriesKey = text.parse().map_err(ParseError::from)?;
        Self::of(key)
    }

    /// Fails if no point of a series can be stored.
    pub fn of(key: SeriesKey) -> Result<Self, Refusal> {
        let size = PreparedWrite::check(&key)?;
        let mut name = String::new();
        write!(name, "{key}").expect("writing to a string never fails");
        Ok(Self {
            name: name.into_boxed_str(),
            key,
            size: u32::try_from(size).unwrap_or(u32::MAX),
            hint: Arc::default(),
        })
    }

    /// Estimates the memory that it takes, in bytes. Labels can take more than their text.
    fn bytes(&self) -> usize {
        let labels = self.key.labels.iter();
        let labels = labels
            .map(|(name, value)| size_of::<(String, String)>() + name.len() + value.len() + 32);
        size_of::<Self>()
            + size_of::<SeriesHint>()
            + 2 * self.name.len()
            + labels.sum::<usize>()
            + 2 * ENTRY_BYTES
    }
}

/// Series that recent requests named, by the text that named them. They take up to a fixed number of bytes, and all of
/// a part of them are forgotten when there would be more.
#[derive(Debug)]
pub struct KnownSeries {
    hasher: std::hash::RandomState,
    shards: Box<[Mutex<Shard>]>,
    max_shard_bytes: usize,
}

/// The texts that have one hash, with their series. Usually there is one.
type SameHash = Vec<(Box<str>, Arc<Known>)>;

/// Texts by their hash, which is worked out once for both the shard and its table.
#[derive(Debug, Default)]
struct Shard {
    by_hash: HashMap<u64, SameHash, BuildHasherDefault<IdHasher>>,
    bytes: usize,
}

impl Shard {
    fn get(&self, hash: u64, text: &str) -> Option<&Arc<Known>> {
        let texts = self.by_hash.get(&hash)?;
        texts
            .iter()
            .find(|(known, _)| **known == *text)
            .map(|(_, known)| known)
    }
}

impl KnownSeries {
    /// Remembers series in up to about `bytes` bytes. With none, it remembers nothing.
    pub fn new(bytes: usize) -> Self {
        Self {
            hasher: std::hash::RandomState::new(),
            shards: (0..SHARDS).map(|_| Mutex::default()).collect(),
            max_shard_bytes: bytes / SHARDS,
        }
    }

    /// Works out the hash of a text, which a request can use for its own table too.
    pub fn hash(&self, text: &str) -> u64 {
        self.hasher.hash_one(text)
    }

    /// The hash of a text, and the shard that holds it.
    fn shard(&self, text: &str) -> (u64, MutexGuard<'_, Shard>) {
        let hash = self.hash(text);
        (hash, self.shard_of(hash))
    }

    fn shard_of(&self, hash: u64) -> MutexGuard<'_, Shard> {
        // The table of the shard mixes the hash again, so the same bits can choose the shard.
        let shard = &self.shards[(hash >> 32) as usize % SHARDS];
        shard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns a series that a text named before, if it is still known.
    #[cfg(test)]
    pub fn get(&self, text: &str) -> Option<Arc<Known>> {
        self.with(text, Arc::clone)
    }

    /// Calls `use_it` with a series that a text named before, if it is still known.
    pub fn with<T>(&self, text: &str, use_it: impl FnOnce(&Arc<Known>) -> T) -> Option<T> {
        let (hash, shard) = self.shard(text);
        shard.get(hash, text).map(use_it)
    }

    /// Does the same with the [`Self::hash`] of the text.
    pub fn with_hashed<T>(
        &self,
        hash: u64,
        text: &str,
        use_it: impl FnOnce(&Arc<Known>) -> T,
    ) -> Option<T> {
        self.shard_of(hash).get(hash, text).map(use_it)
    }

    /// Returns the series that a text names, and remembers it. Fails if no point of it can be stored.
    #[cfg(test)]
    pub fn read(&self, text: &str) -> Result<Arc<Known>, Refusal> {
        self.read_with(text, Arc::clone)
    }

    /// Calls `use_it` with the series that a text names, and remembers it. Fails if no point of it can be stored.
    #[cfg(test)]
    pub fn read_with<T>(
        &self,
        text: &str,
        use_it: impl FnOnce(&Arc<Known>) -> T,
    ) -> Result<T, Refusal> {
        self.read_hashed(self.hash(text), text, use_it)
    }

    /// Does the same with the [`Self::hash`] of the text.
    pub fn read_hashed<T>(
        &self,
        hash: u64,
        text: &str,
        use_it: impl FnOnce(&Arc<Known>) -> T,
    ) -> Result<T, Refusal> {
        if let Some(known) = self.shard_of(hash).get(hash, text) {
            return Ok(use_it(known));
        }
        let known = Arc::new(Known::read(text)?);
        // So that it is also found by the name that a part of a request has.
        let mut texts = vec![text];
        if *known.name != *text {
            texts.push(&known.name);
        }
        let bytes = known.bytes() + texts.iter().map(|text| text.len()).sum::<usize>();
        if bytes <= self.max_shard_bytes / 4 {
            for text in texts {
                let (hash, mut shard) = self.shard(text);
                if shard.get(hash, text).is_some() {
                    continue;
                }
                if shard.bytes + bytes > self.max_shard_bytes {
                    *shard = Shard::default();
                }
                let entry = (text.into(), Arc::clone(&known));
                shard.by_hash.entry(hash).or_default().push(entry);
                shard.bytes += bytes;
            }
        }
        Ok(use_it(&known))
    }
}

#[cfg(test)]
mod tests {
    use super::KnownSeries;

    #[test]
    fn a_series_is_found_by_any_of_its_names() {
        let known = KnownSeries::new(1 << 20);
        let first = known.read("cpu{b=\"2\",a=\"1\"}").unwrap();
        assert_eq!(&*first.name, "cpu{a=\"1\",b=\"2\"}");
        for text in ["cpu{b=\"2\",a=\"1\"}", "cpu{a=\"1\",b=\"2\"}"] {
            assert!(std::sync::Arc::ptr_eq(&known.get(text).unwrap(), &first));
        }
        assert!(known.get("cpu").is_none());
    }

    #[test]
    fn series_that_can_not_be_written_are_refused() {
        let known = KnownSeries::new(1 << 20);
        for text in ["a/b", "cpu{a=1}", "cpu{__name__=\"a\"}"] {
            assert!(known.read(text).is_err(), "{text}");
            assert!(known.get(text).is_none());
        }
    }

    /// Otherwise, clients that send ever new series would take more and more memory.
    #[test]
    fn the_memory_stays_within_its_limit() {
        let known = KnownSeries::new(1 << 20);
        for number in 0..20_000 {
            known.read(&format!("cpu{{host=\"{number}\"}}")).unwrap();
        }
        let shards = known.shards.iter().map(|shard| shard.lock().unwrap());
        let bytes: usize = shards.map(|shard| shard.bytes).sum();
        assert!((1..=1 << 20).contains(&bytes), "{bytes}");
        let none = KnownSeries::new(0);
        none.read("cpu").unwrap();
        assert!(none.get("cpu").is_none());
    }
}

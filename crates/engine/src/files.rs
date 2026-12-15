//! What backups and restores have in common when they handle files.

use std::{fmt, io, path::Path};

use nova_storage::StorageError;

use crate::EngineError;

/// Names the file in an error from the system.
pub fn at(path: &Path, error: io::Error) -> EngineError {
    let path = path.to_owned();
    StorageError::Io {
        path,
        source: error,
    }
    .into()
}

/// A size for people.
pub struct Bytes(pub u64);

impl fmt::Display for Bytes {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let units = [("GiB", 30), ("MiB", 20), ("KiB", 10)];
        let unit = units.into_iter().find(|(_, shift)| self.0 >> shift > 0);
        let Some((unit, shift)) = unit else {
            return write!(formatter, "{} bytes", self.0);
        };
        // Rounding up could say that something fits that doesn't.
        let tenths = (self.0 >> (shift - 10)) * 10 / 1024;
        write!(formatter, "{}.{} {unit}", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
mod tests {
    use super::Bytes;

    #[test]
    fn sizes_are_never_rounded_up() {
        for (bytes, expected) in [
            (0, "0 bytes"),
            (1023, "1023 bytes"),
            (1024, "1.0 KiB"),
            (1024 * 1024 - 1, "1023.9 KiB"),
            (48 << 30, "48.0 GiB"),
            (1_610_612_736, "1.5 GiB"),
            (u64::MAX, "17179869183.9 GiB"),
        ] {
            assert_eq!(Bytes(bytes).to_string(), expected);
        }
    }
}

//! Expanding bodies that are compressed with Snappy, in the form without frames.

use crate::{Malformed, message::read_varint};

/// Most bytes that say how large a body is after it was expanded. They come first.
pub const SIZE_BYTES: usize = 5;

/// How many times larger a body can become at most. The densest element of Snappy turns 3 bytes into 64.
const MAX_GROWTH: usize = 22;

/// Returns how large a body will be, from its first bytes. `None` means that more of them are needed, which is never the
/// case after [`SIZE_BYTES`].
///
/// # Errors
///
/// Fails if these bytes aren't such a size.
pub fn announced_size(start: &[u8]) -> Result<Option<usize>, Malformed> {
    let start = &start[..start.len().min(SIZE_BYTES)];
    if start.len() < SIZE_BYTES && start.iter().all(|byte| byte & 0x80 != 0) {
        return Ok(None);
    }
    let size = read_varint(&mut &start[..]).ok();
    size.and_then(|size| u32::try_from(size).ok())
        .and_then(|size| usize::try_from(size).ok())
        .map(Some)
        .ok_or(Malformed("it isn't compressed with Snappy"))
}

/// Returns how large a body can be at most that expands to some bytes.
#[must_use]
pub const fn max_compressed(expanded: usize) -> usize {
    expanded.saturating_add(expanded / 6).saturating_add(32)
}

/// Checks that a body can have the size that it announces.
///
/// # Errors
///
/// Fails if it is too short or too long for that.
pub const fn check_size(compressed: usize, expanded: usize) -> Result<(), Malformed> {
    if compressed > max_compressed(expanded) {
        return Err(Malformed("it is longer than the size that it announces"));
    }
    if expanded > compressed.saturating_mul(MAX_GROWTH) {
        return Err(Malformed("it is too short for the size that it announces"));
    }
    Ok(())
}

/// Expands a complete body to the size that it announces.
///
/// This takes exactly as much memory as [`announced_size`] returns. Compare that with a limit, and call [`check_size`],
/// before this.
///
/// # Errors
///
/// Fails if the body isn't compressed with Snappy, or has another size than it announces.
pub fn expand(body: &[u8]) -> Result<Vec<u8>, Malformed> {
    const WRONG: Malformed = Malformed("it can't be expanded with Snappy");
    let mut expanded = vec![0; announced_size(body)?.ok_or(WRONG)?];
    let length = snap::raw::Decoder::new()
        .decompress(body, &mut expanded)
        .map_err(|_| WRONG)?;
    if length == expanded.len() {
        Ok(expanded)
    } else {
        Err(WRONG)
    }
}

#[cfg(test)]
mod tests {
    use super::{SIZE_BYTES, announced_size, check_size, expand, max_compressed};

    fn compress(bytes: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(bytes).unwrap()
    }

    #[test]
    fn the_size_is_known_from_the_first_bytes() {
        for (start, expected) in [
            (&[][..], Ok(None)),
            (&[0x80], Ok(None)),
            (&[0xff; 4], Ok(None)),
            (&[0], Ok(Some(0))),
            (&[0x7f, 0xff], Ok(Some(127))),
            (&[0x80, 0x01], Ok(Some(128))),
            (&[0xff, 0xff, 0xff, 0xff, 0x0f], Ok(Some(u32::MAX as usize))),
            // More than 32 bits.
            (&[0xff, 0xff, 0xff, 0xff, 0x1f], Err(())),
            // It doesn't end.
            (&[0x80; SIZE_BYTES], Err(())),
            (&[0xff; 12], Err(())),
        ] {
            assert_eq!(announced_size(start).map_err(|_| ()), expected, "{start:?}");
        }
    }

    #[test]
    fn possible_sizes_are_accepted_and_others_are_not() {
        // The densest and the least dense data there is.
        let zeros = vec![0; 1 << 20];
        let noise: Vec<u8> = (0_u32..1 << 18)
            .flat_map(|number| {
                number
                    .wrapping_mul(0x9e37_79b1)
                    .rotate_left(number)
                    .to_le_bytes()
            })
            .collect();
        for bytes in [&[][..], b"a", &zeros, &noise] {
            let body = compress(bytes);
            assert_eq!(announced_size(&body), Ok(Some(bytes.len())));
            assert!(body.len() <= max_compressed(bytes.len()));
            assert_eq!(check_size(body.len(), bytes.len()), Ok(()));
            assert_eq!(expand(&body).as_deref(), Ok(bytes));
        }
        assert!(check_size(100, 2_201).is_err());
        assert!(check_size(0, 1).is_err());
        assert!(check_size(34, 1).is_err());
        assert!(check_size(usize::MAX, usize::MAX).is_ok());
    }

    #[test]
    fn other_bodies_are_refused() {
        let body = compress(b"a text that is long enough to have parts, parts, parts, parts");
        for end in 0..body.len() {
            assert!(expand(&body[..end]).is_err(), "{end}");
        }
        let longer = [&body[..], &[0, b'x']].concat();
        assert!(expand(&longer).is_err());
        // With frames, as in files.
        assert!(expand(b"\xff\x06\x00\x00sNaPpY").is_err());
        assert!(expand(b"\x1f\x8b\x08").is_err());
    }
}

//! When notes about segments that a database never got end. Nothing can bring their points back, so a note is over once
//! no read could see the points even if they were there: they would have expired, or clients deleted them.

use nova_storage::Gap;

use crate::{
    deletions::{Deletions, Hidden},
    retention::Cutoffs,
};

/// What is left of a note.
#[derive(Clone, Debug, PartialEq)]
pub enum Left {
    /// This much, which can be less than before if a part of its time was deleted.
    Some(Gap),
    /// Every point that it can mean would have expired.
    Expired,
    /// Clients deleted all of its time.
    Deleted,
}

/// Returns what is left of a note without a block.
///
/// If it doesn't say which series it is about, the longest limit of all decides, and no deletion ends it, since each is
/// only for some series. A note that doesn't say when its points were never ends here.
///
/// A deletion is forgotten once its points are gone from every file, and no file has those of a note. So this has to see
/// each deletion before that, and what it leaves has to be stored.
pub fn left_of(note: &Gap, cutoffs: Option<&Cutoffs>, deletions: &Deletions) -> Left {
    if cutoffs.is_some_and(|cutoffs| cutoffs.include(note)) {
        return Left::Expired;
    }
    let Some(key) = &note.series else {
        return Left::Some(note.clone());
    };
    // As for a segment that is there: later deletions have higher numbers, and earlier ones were for other points.
    let hidden = Hidden::in_numbered(&deletions.of(key), note.segment);
    // A part in the middle stays in the note, which then says that more may be missing than is.
    let left = hidden.around(note.start, note.end);
    match (left.first(), left.last()) {
        (Some(&(start, _)), Some(&(_, end))) => Left::Some(Gap {
            start,
            end,
            ..note.clone()
        }),
        _ => Left::Deleted,
    }
}

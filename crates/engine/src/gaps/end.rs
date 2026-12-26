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

impl crate::Shared {
    /// Stores what is left of the notes about segments that this database never got, and returns those that ended, with
    /// why. Nothing changes if none did.
    pub(crate) fn end_notes(
        &self,
        cutoffs: Option<&Cutoffs>,
        deletions: &Deletions,
    ) -> Result<Vec<(Gap, &'static str)>, crate::EngineError> {
        let notes = self.gaps.wide();
        let (mut left, mut ended) = (Vec::with_capacity(notes.len()), Vec::new());
        for note in &notes {
            match left_of(note, cutoffs, deletions) {
                Left::Some(note) => left.push(note),
                Left::Expired => ended.push((note.clone(), "expired")),
                Left::Deleted => ended.push((note.clone(), "deleted")),
            }
        }
        if left == notes {
            return Ok(ended);
        }
        let generation = self.gaps.next_generation();
        let stored = self.gaps.notes_with(&left);
        self.with_reserve(|| {
            Ok(nova_storage::store_gaps(
                &self.directory,
                generation,
                &stored,
            )?)
        })?;
        self.gaps.set_wide(left.clone());
        self.write_memory().set_left_out(left);
        Ok(ended)
    }
}

//! Input editing by grapheme cluster, with word movement by Unicode word boundaries.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation;

/// A selection from `anchor` to `caret`, in byte indices; empty if equal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Cursor {
    /// Where movement and typing happen.
    pub(crate) caret: usize,
    /// The other end.
    pub(crate) anchor: usize,
}

impl Cursor {
    pub(crate) fn at(pos: usize) -> Cursor {
        Cursor {
            caret: pos,
            anchor: pos,
        }
    }

    /// Selects all of `text`, with the caret at its end.
    pub(crate) fn all(text: &str) -> Cursor {
        Cursor {
            caret: text.len(),
            anchor: 0,
        }
    }

    pub(crate) fn selection(self) -> Range<usize> {
        self.caret.min(self.anchor)..self.caret.max(self.anchor)
    }

    pub(crate) fn has_selection(self) -> bool {
        self.caret != self.anchor
    }

    /// `extend` keeps the anchor.
    pub(crate) fn move_to(&mut self, pos: usize, extend: bool) {
        self.caret = pos;
        if !extend {
            self.anchor = pos;
        }
    }

    /// Clamps both ends to `text` and char boundaries after outside changes.
    pub(crate) fn clamp(self, text: &str) -> Cursor {
        let fit = |mut pos: usize| {
            pos = pos.min(text.len());
            while !text.is_char_boundary(pos) {
                pos -= 1;
            }
            pos
        };
        Cursor {
            caret: fit(self.caret),
            anchor: fit(self.anchor),
        }
    }
}

/// Replaces the selection and puts the caret after `insert`.
pub(crate) fn replace(text: &mut String, cursor: &mut Cursor, insert: &str) {
    let range = cursor.selection();
    text.replace_range(range.clone(), insert);
    *cursor = Cursor::at(range.start + insert.len());
}

/// Deletes the selection or the previous grapheme. Returns whether the text changed.
pub(crate) fn backspace(text: &mut String, cursor: &mut Cursor) -> bool {
    if !cursor.has_selection() {
        cursor.anchor = prev_grapheme(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

/// Same, forwards.
pub(crate) fn delete(text: &mut String, cursor: &mut Cursor) -> bool {
    if !cursor.has_selection() {
        cursor.anchor = next_grapheme(text, cursor.caret);
    }
    delete_selection(text, cursor)
}

/// Returns whether the text changed.
fn delete_selection(text: &mut String, cursor: &mut Cursor) -> bool {
    let range = cursor.selection();
    *cursor = Cursor::at(range.start);
    if range.is_empty() {
        return false;
    }
    text.replace_range(range, "");
    true
}

/// Returns 0 at the start.
pub(crate) fn prev_grapheme(text: &str, pos: usize) -> usize {
    text[..pos].grapheme_indices(true).next_back().map_or(0, |(at, _)| at)
}

/// Returns the length at the end.
pub(crate) fn next_grapheme(text: &str, pos: usize) -> usize {
    pos + text[pos..].graphemes(true).next().map_or(0, str::len)
}

/// Has letters or digits (including CJK).
fn is_word(segment: &str) -> bool {
    segment.chars().any(char::is_alphanumeric)
}

/// Start of the previous word, skipping spaces and punctuation.
pub(crate) fn prev_word(text: &str, pos: usize) -> usize {
    text[..pos]
        .split_word_bound_indices()
        .rev()
        .find(|(_, w)| is_word(w))
        .map_or(0, |(at, _)| at)
}

/// End of the next word.
pub(crate) fn next_word(text: &str, pos: usize) -> usize {
    text[pos..]
        .split_word_bound_indices()
        .find(|(_, w)| is_word(w))
        .map_or(text.len(), |(at, w)| pos + at + w.len())
}

/// The word at `pos` (double click); the last word at the end.
pub(crate) fn word_at(text: &str, pos: usize) -> Range<usize> {
    let mut last = 0..0;
    for (at, w) in text.split_word_bound_indices() {
        last = at..at + w.len();
        if pos < at + w.len() {
            break;
        }
    }
    last
}

#[cfg(test)]
mod tests;

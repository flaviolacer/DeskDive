//! UTF-8 byte offsets match the text layout. Move by visible graphemes.
use std::{collections::VecDeque, ops::Range};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Clone, Copy, Default)]
pub(crate) struct Selection {
    pub anchor: usize,
    pub caret: usize,
}
impl Selection {
    fn range(self) -> Range<usize> {
        self.anchor.min(self.caret)..self.anchor.max(self.caret)
    }
}
#[derive(Default)]
pub(crate) struct Editor {
    pub selection: Selection,
    undo: VecDeque<(String, Selection)>,
    redo: Vec<(String, Selection)>,
}

pub(crate) enum Edit {
    SelectAll,
    Move {
        right: bool,
        extend: bool,
        edge: bool,
    },
    Copy,
    Cut,
    Paste,
    Undo,
    Redo,
    Delete,
}

fn step(text: &str, caret: usize, right: bool) -> usize {
    if right {
        text[caret..]
            .graphemes(true)
            .next()
            .map_or(text.len(), |g| caret + g.len())
    } else {
        text[..caret]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }
}

impl Editor {
    pub fn reset(&mut self, text: &str) {
        *self = Self::default();
        self.collapse(text.len());
    }
    fn collapse(&mut self, at: usize) {
        self.selection = Selection {
            anchor: at,
            caret: at,
        };
    }
    pub fn selected<'a>(&self, text: &'a str) -> &'a str {
        &text[self.selection.range()]
    }
    pub fn insert(&mut self, text: &mut String, value: &str) {
        let single: String = value
            .replace("\r\n", " ")
            .chars()
            .filter_map(|c| match c {
                '\r' | '\n' | '\t' | '\u{2028}' | '\u{2029}' => Some(' '),
                c if c.is_control() => None,
                _ => Some(c),
            })
            .collect();
        if !single.is_empty() {
            self.replace(text, self.selection.range(), &single)
        }
    }
    fn replace(&mut self, text: &mut String, range: Range<usize>, value: &str) {
        if range.is_empty() && value.is_empty() {
            return;
        }
        self.redo.clear();
        self.undo.push_back((text.clone(), self.selection));
        while self.undo.len() > 50
            || (self.undo.len() > 1
                && self.undo.iter().map(|s| s.0.len()).sum::<usize>() > 2 * 1024 * 1024)
        {
            self.undo.pop_front();
        }
        let end = range.start + value.len();
        text.replace_range(range, value);
        // A combining character on the right can join the inserted text.
        let caret = text
            .grapheme_indices(true)
            .map(|(i, _)| i)
            .find(|i| *i >= end)
            .unwrap_or(text.len());
        self.collapse(caret);
    }
    pub fn delete(&mut self, text: &mut String, forward: bool) {
        let mut range = self.selection.range();
        if range.is_empty() {
            if forward {
                range.end = step(text, range.end, true);
            } else {
                range.start = step(text, range.start, false);
            }
        }
        self.replace(text, range, "");
    }
    pub fn move_caret(&mut self, text: &str, right: bool, extend: bool, edge: bool) {
        let range = self.selection.range();
        let at = if edge {
            if right { text.len() } else { 0 }
        } else if !extend && !range.is_empty() {
            if right { range.end } else { range.start }
        } else {
            step(text, self.selection.caret, right)
        };
        self.selection.caret = at;
        if !extend {
            self.collapse(at);
        }
    }
    pub fn undo(&mut self, text: &mut String, redo: bool) {
        let item = if redo {
            self.redo.pop()
        } else {
            self.undo.pop_back()
        };
        if let Some((prior, selection)) = item {
            let current = (std::mem::replace(text, prior), self.selection);
            if redo {
                self.undo.push_back(current);
            } else {
                self.redo.push(current);
            }
            self.selection = selection;
        }
    }
    pub fn select_all(&mut self, text: &str) {
        self.selection = Selection {
            anchor: 0,
            caret: text.len(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caret_and_backspace_respect_composed_characters() {
        let mut e = Editor::default();
        let mut t = String::new();
        e.insert(&mut t, "a\u{301}👨‍👧Z");
        e.move_caret(&t, false, false, false);
        e.delete(&mut t, false);
        assert_eq!(t, "a\u{301}Z");
        e.move_caret(&t, false, true, false);
        assert_eq!(e.selected(&t), "a\u{301}");
        e.insert(&mut t, "B");
        assert_eq!(t, "BZ");
        e.undo(&mut t, false);
        assert_eq!(e.selected(&t), "a\u{301}");
        e.move_caret(&t, true, false, false);
        e.insert(&mut t, "!");
        assert_eq!(t, "a\u{301}!Z");
        e.move_caret(&t, false, false, true);
        e.move_caret(&t, true, true, false);
        assert_eq!(e.selected(&t), "a\u{301}");
    }
}

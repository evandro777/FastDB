//! The text being edited: the caret, the selection, undo and redo, and the editing rules that depend on the text
//! (indent, words). It knows nothing about rows or windows: offsets are bytes of the text
//! and always sit on a char boundary. Moving by visual rows is `editor.rs`, which also has the wrap.
//! shortcut: a "character" is a Unicode code point, so deleting an emoji with a joiner takes several presses; upgrade
//! with `unicode-segmentation` together with the column width (`wrap.rs`).
use std::ops::Range;

/// How far an edit may be merged with the one before it, so one undo takes back a whole word typed or a run of deletes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Typing,
    Backspace,
    Delete,
    Other,
}

struct Edit {
    at: usize,
    removed: String,
    inserted: String,
    /// (anchor, cursor) before and after.
    before: (usize, usize),
    after: (usize, usize),
    kind: Kind,
}

/// Undo steps kept; the oldest go first. A step is a few bytes except for a big paste.
const MAX_UNDO: usize = 5000;
const INDENT: usize = 4;

#[derive(Default)]
pub struct Buffer {
    text: String,
    cursor: usize,
    anchor: usize,
    /// The column the caret goes back to when it moves through a shorter row; set by vertical moves only.
    want_col: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    /// Spaces a Tab adds; 0 (not set) means `INDENT`.
    pub indent_width: usize,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Word,
    Space,
    Newline,
    Other,
}

fn class(c: char) -> Class {
    if c == '\n' {
        Class::Newline
    } else if c.is_whitespace() {
        Class::Space
    } else if c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Other
    }
}

/// `\r\n` and a lone `\r` become `\n`: the buffer only knows one line ending.
fn normalize(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

impl Buffer {
    fn width(&self) -> usize {
        if self.indent_width == 0 {
            INDENT
        } else {
            self.indent_width
        }
    }

    pub fn new(text: &str) -> Self {
        Self {
            text: normalize(text),
            ..Self::default()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn want_col(&self) -> Option<usize> {
        self.want_col
    }

    /// The selected bytes, if any.
    pub fn selection(&self) -> Option<Range<usize>> {
        (self.cursor != self.anchor).then(|| self.cursor.min(self.anchor)..self.cursor.max(self.anchor))
    }

    fn clamp(&self, offset: usize) -> usize {
        let mut o = offset.min(self.text.len());
        while !self.text.is_char_boundary(o) {
            o -= 1;
        }
        o
    }

    /// Moves the caret; `extend` keeps the anchor, so the text between them is selected.
    pub fn set_cursor(&mut self, offset: usize, extend: bool) {
        self.cursor = self.clamp(offset);
        if !extend {
            self.anchor = self.cursor;
        }
        self.want_col = None;
    }

    /// A vertical move: the caret goes to `offset` but remembers `col` for the next one.
    pub fn set_cursor_keep_col(&mut self, offset: usize, extend: bool, col: usize) {
        self.set_cursor(offset, extend);
        self.want_col = Some(col);
    }

    pub fn select(&mut self, range: Range<usize>) {
        self.anchor = self.clamp(range.start);
        self.cursor = self.clamp(range.end);
        self.want_col = None;
    }

    pub fn select_all(&mut self) {
        self.select(0..self.text.len());
    }

    pub fn prev_char(&self, offset: usize) -> usize {
        self.text[..offset].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    pub fn next_char(&self, offset: usize) -> usize {
        offset + self.text[offset..].chars().next().map_or(0, char::len_utf8)
    }

    /// Start of the word before `offset`: spaces are skipped, then one run of letters or one run of punctuation.
    pub fn word_start(&self, offset: usize) -> usize {
        let mut it = self.text[..offset].char_indices().rev().peekable();
        if it.peek().is_some_and(|(_, c)| *c == '\n') {
            return self.prev_char(offset);
        }
        while it.peek().is_some_and(|(_, c)| class(*c) == Class::Space) {
            it.next();
        }
        let Some(&(_, first)) = it.peek() else { return 0 };
        let kind = class(first);
        let mut start = offset;
        for (i, c) in it {
            if class(c) != kind {
                return start;
            }
            start = i;
        }
        0
    }

    /// End of the word after `offset`, the mirror of `word_start`.
    pub fn word_end(&self, offset: usize) -> usize {
        let rest = &self.text[offset..];
        if rest.starts_with('\n') {
            return offset + 1;
        }
        let mut it = rest.char_indices().peekable();
        while it.peek().is_some_and(|(_, c)| class(*c) == Class::Space) {
            it.next();
        }
        let Some(&(_, first)) = it.peek() else {
            return self.text.len();
        };
        let kind = class(first);
        for (i, c) in it {
            if class(c) != kind {
                return offset + i;
            }
        }
        self.text.len()
    }

    /// The word (or the run of spaces, or the punctuation) under `offset`, for a double click.
    pub fn word_at(&self, offset: usize) -> Range<usize> {
        let at = self.clamp(offset);
        let kind = self.text[at..]
            .chars()
            .next()
            .or_else(|| self.text[..at].chars().next_back())
            .map_or(Class::Newline, class);
        let mut start = at;
        for (i, c) in self.text[..at].char_indices().rev() {
            if class(c) != kind {
                break;
            }
            start = i;
        }
        let mut end = at;
        for (i, c) in self.text[at..].char_indices() {
            if class(c) != kind {
                break;
            }
            end = at + i + c.len_utf8();
        }
        start..end
    }

    pub fn line_start(&self, offset: usize) -> usize {
        self.text[..offset].rfind('\n').map_or(0, |i| i + 1)
    }

    pub fn line_end(&self, offset: usize) -> usize {
        self.text[offset..].find('\n').map_or(self.text.len(), |i| offset + i)
    }

    /// The whole line with its line ending, for a triple click.
    pub fn line_range(&self, offset: usize) -> Range<usize> {
        let at = self.clamp(offset);
        self.line_start(at)..(self.line_end(at) + 1).min(self.text.len())
    }

    fn apply(&mut self, range: Range<usize>, with: &str, kind: Kind) {
        let removed = self.text[range.clone()].to_string();
        let before = (self.anchor, self.cursor);
        self.text.replace_range(range.clone(), with);
        let end = range.start + with.len();
        (self.anchor, self.cursor) = (end, end);
        self.want_col = None;
        self.redo.clear();
        let edit = Edit {
            at: range.start,
            removed,
            inserted: with.to_string(),
            before,
            after: (end, end),
            kind,
        };
        match self.undo.last_mut() {
            // Typing continues the run it ends; a backspace or a delete grows the run it touches.
            Some(last) if kind == Kind::Typing && last.kind == kind && last.at + last.inserted.len() == edit.at => {
                last.inserted.push_str(&edit.inserted);
                last.after = edit.after;
            }
            Some(last) if kind == Kind::Backspace && last.kind == kind && edit.at + edit.removed.len() == last.at => {
                last.removed.insert_str(0, &edit.removed);
                last.at = edit.at;
                last.after = edit.after;
            }
            Some(last) if kind == Kind::Delete && last.kind == kind && edit.at == last.at => {
                last.removed.push_str(&edit.removed);
                last.after = edit.after;
            }
            _ => {
                self.undo.push(edit);
                if self.undo.len() > MAX_UNDO {
                    self.undo.remove(0);
                }
            }
        }
    }

    /// Types `s` over the selection. One character is typing (it merges with the run before it); anything else is a
    /// step of its own.
    pub fn insert(&mut self, s: &str) {
        let s = normalize(s);
        if s.is_empty() {
            return;
        }
        let single = s.chars().count() == 1 && s != "\n" && self.selection().is_none();
        let range = self.selection().unwrap_or(self.cursor..self.cursor);
        self.apply(range, &s, if single { Kind::Typing } else { Kind::Other });
    }

    pub fn backspace(&mut self, by_word: bool) {
        if let Some(range) = self.selection() {
            return self.apply(range, "", Kind::Other);
        }
        if self.cursor > 0 {
            let start = if by_word {
                self.word_start(self.cursor)
            } else {
                self.prev_char(self.cursor)
            };
            self.apply(start..self.cursor, "", Kind::Backspace);
        }
    }

    pub fn delete(&mut self, by_word: bool) {
        if let Some(range) = self.selection() {
            return self.apply(range, "", Kind::Other);
        }
        if self.cursor < self.text.len() {
            let end = if by_word {
                self.word_end(self.cursor)
            } else {
                self.next_char(self.cursor)
            };
            self.apply(self.cursor..end, "", Kind::Delete);
        }
    }

    /// Enter: keeps the indent.
    pub fn newline(&mut self) {
        let range = self.selection().unwrap_or(self.cursor..self.cursor);
        let start = self.line_start(range.start);
        let indent: String = self.text[start..range.start]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        self.apply(range, &format!("\n{indent}"), Kind::Other);
    }

    /// Tab: spaces up to the next multiple of `indent_width` columns, or every selected line indented by that many.
    /// `back` (Shift+Tab) takes up to that many leading spaces (or one tab) off each line.
    pub fn indent(&mut self, back: bool) {
        let width = self.width();
        let sel = self.selection();
        if sel.is_none() && !back {
            let col = self.text[self.line_start(self.cursor)..self.cursor].chars().count();
            return self.insert(&" ".repeat(width - col % width));
        }
        let at = sel.clone().unwrap_or(self.cursor..self.cursor);
        let start = self.line_start(at.start);
        // A selection that ends at the start of a line does not include that line.
        let end_probe = if sel.is_some() && at.end > at.start && self.text[..at.end].ends_with('\n') {
            at.end - 1
        } else {
            at.end
        };
        let end = self.line_end(end_probe);
        let block: String = self.text[start..end]
            .split('\n')
            .map(|line| {
                if !back {
                    return if line.is_empty() {
                        String::new()
                    } else {
                        format!("{}{line}", " ".repeat(width))
                    };
                }
                if let Some(rest) = line.strip_prefix('\t') {
                    return rest.to_string();
                }
                let spaces = line.chars().take(width).take_while(|c| *c == ' ').count();
                line[spaces..].to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        if block == self.text[start..end] {
            return;
        }
        let new_end = start + block.len();
        let had_selection = sel.is_some();
        let cursor_in_line = self.cursor;
        self.apply(start..end, &block, Kind::Other);
        if had_selection {
            self.select(start..new_end);
        } else {
            // One line: the caret keeps its place in the text, so it moves with the indent that was added or removed.
            let delta = block.len() as isize - (end - start) as isize;
            self.set_cursor((cursor_in_line as isize + delta).max(start as isize) as usize, false);
        }
    }

    /// Takes the selection out for Cut; None when nothing is selected.
    pub fn cut(&mut self) -> Option<String> {
        let range = self.selection()?;
        let text = self.text[range.clone()].to_string();
        self.apply(range, "", Kind::Other);
        Some(text)
    }

    pub fn undo(&mut self) -> bool {
        let Some(e) = self.undo.pop() else { return false };
        self.text.replace_range(e.at..e.at + e.inserted.len(), &e.removed);
        (self.anchor, self.cursor) = e.before;
        self.want_col = None;
        self.redo.push(e);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(e) = self.redo.pop() else { return false };
        self.text.replace_range(e.at..e.at + e.removed.len(), &e.inserted);
        (self.anchor, self.cursor) = e.after;
        self.want_col = None;
        self.undo.push(e);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, cursor: usize) -> Buffer {
        let mut b = Buffer::new(text);
        b.set_cursor(cursor, false);
        b
    }

    #[test]
    fn typing_inserts_at_the_caret_and_replaces_a_selection() {
        let mut b = at("hello world", 5);
        b.insert("!");
        assert_eq!((b.text(), b.cursor()), ("hello! world", 6));
        b.select(0..5);
        b.insert("bye");
        assert_eq!((b.text(), b.cursor()), ("bye! world", 3));
    }

    #[test]
    fn line_endings_are_normalized_on_load_and_paste() {
        assert_eq!(Buffer::new("a\r\nb\rc").text(), "a\nb\nc");
        let mut b = Buffer::new("");
        b.insert("x\r\ny");
        assert_eq!(b.text(), "x\ny");
    }

    #[test]
    fn backspace_and_delete_work_on_chars_not_bytes() {
        let mut b = at("aéb", 3);
        b.backspace(false);
        assert_eq!(b.text(), "ab");
        let mut b = at("aéb", 1);
        b.delete(false);
        assert_eq!(b.text(), "ab");
        let mut b = at("x", 0);
        b.backspace(false);
        b.set_cursor(1, false);
        b.delete(false);
        assert_eq!(b.text(), "x");
    }

    #[test]
    fn words_stop_at_the_classes() {
        let b = Buffer::new("foo_bar  baz.qux");
        assert_eq!(b.word_end(0), 7);
        assert_eq!(b.word_end(7), 12);
        assert_eq!(b.word_end(12), 13);
        assert_eq!(b.word_start(16), 13);
        assert_eq!(b.word_start(13), 12);
        assert_eq!(b.word_start(9), 0);
        assert_eq!(b.word_at(1), 0..7);
        assert_eq!(b.word_at(8), 7..9);
        assert_eq!(b.word_at(12), 12..13);
    }

    #[test]
    fn ctrl_backspace_deletes_the_word_before() {
        let mut b = at("one two  ", 9);
        b.backspace(true);
        assert_eq!(b.text(), "one ");
    }

    #[test]
    fn undo_takes_back_a_whole_typed_word_and_redo_puts_it_back() {
        let mut b = Buffer::new("");
        for c in "hello".chars() {
            b.insert(&c.to_string());
        }
        b.insert("\n");
        b.insert("x");
        assert!(b.undo());
        assert_eq!(b.text(), "hello\n");
        assert!(b.undo());
        assert_eq!(b.text(), "hello");
        assert!(b.undo());
        assert_eq!((b.text(), b.cursor()), ("", 0));
        assert!(!b.undo());
        assert!(b.redo() && b.redo());
        assert_eq!((b.text(), b.cursor()), ("hello\n", 6));
    }

    #[test]
    fn a_new_edit_clears_redo_and_runs_of_backspace_are_one_step() {
        let mut b = at("abcdef", 6);
        b.backspace(false);
        b.backspace(false);
        b.backspace(false);
        assert_eq!(b.text(), "abc");
        assert!(b.undo());
        assert_eq!((b.text(), b.cursor()), ("abcdef", 6));
        b.insert("z");
        assert!(!b.redo());
    }

    #[test]
    fn undo_restores_the_selection_that_was_replaced() {
        let mut b = Buffer::new("hello world");
        b.select(0..5);
        b.insert("bye");
        b.undo();
        assert_eq!((b.text(), b.selection()), ("hello world", Some(0..5)));
    }

    #[test]
    fn enter_keeps_the_indent() {
        let mut b = at("    code", 8);
        b.newline();
        assert_eq!(b.text(), "    code\n    ");
        assert_eq!(b.cursor(), 13);
    }

    #[test]
    fn tab_pads_to_the_next_stop_and_shift_tab_takes_it_back() {
        let mut b = at("ab", 2);
        b.indent(false);
        assert_eq!(b.text(), "ab  ");
        let mut b = at("    x", 5);
        b.indent(true);
        assert_eq!((b.text(), b.cursor()), ("x", 1));
        let mut b = at("\tx", 2);
        b.indent(true);
        assert_eq!(b.text(), "x");
    }

    #[test]
    fn tab_on_a_selection_indents_every_line_and_keeps_it_selected() {
        let mut b = Buffer::new("a\n\nb\nc");
        b.select(0..4);
        b.indent(false);
        assert_eq!(b.text(), "    a\n\n    b\nc");
        assert_eq!(b.selection(), Some(0..12));
        b.indent(true);
        assert_eq!(b.text(), "a\n\nb\nc");
        assert!(b.undo());
        assert_eq!(b.text(), "    a\n\n    b\nc");
    }

    #[test]
    fn a_selection_ending_at_a_line_start_does_not_indent_that_line() {
        let mut b = Buffer::new("a\nb\nc");
        b.select(0..4);
        b.indent(false);
        assert_eq!(b.text(), "    a\n    b\nc");
    }

    #[test]
    fn cut_returns_the_selection_and_removes_it() {
        let mut b = Buffer::new("hello world");
        b.select(5..11);
        assert_eq!(b.cut().as_deref(), Some(" world"));
        assert_eq!(b.text(), "hello");
        assert_eq!(b.cut(), None);
    }

    #[test]
    fn line_helpers() {
        let b = Buffer::new("ab\ncd\n");
        assert_eq!((b.line_start(4), b.line_end(4)), (3, 5));
        assert_eq!(b.line_range(4), 3..6);
        assert_eq!(b.line_range(6), 6..6);
    }
}

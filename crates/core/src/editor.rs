//! One open text: the buffer plus its soft wrap, and everything the person does to it with keys and mouse. The window
//! only forwards events (`Key`, `Mods`, a row and column for a click) and draws what this reports, so the behaviour is
//! testable without one. Moving up and down goes by visual rows, which is why the wrap lives next to the buffer.
use std::ops::Range;

use crate::{
    buffer::Buffer,
    highlight::{Highlighter, Role},
    wrap::{Row, Wrapped},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Backspace,
    Delete,
    Enter,
    Tab,
}

#[derive(Clone, Copy, Default)]
pub struct Mods {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// What a Ctrl+letter asks of the window, which owns the clipboard.
#[derive(PartialEq, Eq, Debug)]
pub enum Shortcut {
    /// Not one of the editor's: let the window try it.
    Ignored,
    Handled,
    /// Put this on the clipboard (the text was already removed for Cut).
    Copy(String),
    Paste,
}

/// A run of text on one visual row that is drawn in one color: `col` counts chars from the left edge of the text.
#[derive(PartialEq, Eq, Debug)]
pub struct RowSpan {
    pub row: usize,
    pub col: usize,
    pub text: String,
    pub role: Role,
}

pub struct Editor {
    pub buf: Buffer,
    wrapped: Wrapped,
    cols: usize,
    /// The file name the grammar comes from, kept so the highlighter can be made when the grammars finish loading.
    name: String,
    highlighter: Option<Highlighter>,
    /// What `find` last looked for (lowercase), to mark the other matches in view.
    needle: String,
}

impl Editor {
    pub fn new(text: &str, cols: usize) -> Self {
        let mut e = Self {
            buf: Buffer::new(text),
            wrapped: Wrapped::default(),
            cols: cols.max(1),
            name: String::new(),
            highlighter: None,
            needle: String::new(),
        };
        e.sync();
        e
    }

    /// Selects the next (or previous) match of `needle`, wrapping around; `stay` keeps a match that is already selected
    /// (typing refines it). Returns which match is now selected (from 1) and how many there are; (0, 0) when none.
    /// shortcut: case-insensitive for ASCII only (keeps byte offsets), when someone searches "É" by "é".
    pub fn find(&mut self, needle: &str, forward: bool, stay: bool) -> (usize, usize) {
        let needle = needle.to_ascii_lowercase();
        self.needle.clone_from(&needle);
        if needle.is_empty() {
            return (0, 0);
        }
        let text = self.buf.text().to_ascii_lowercase();
        let sel = self.buf.selection().unwrap_or(self.buf.cursor()..self.buf.cursor());
        let at = if forward {
            let from = if stay { sel.start } else { sel.end };
            text[from..]
                .find(&needle)
                .map(|i| i + from)
                .or_else(|| text.find(&needle))
        } else {
            text[..sel.start].rfind(&needle).or_else(|| text.rfind(&needle))
        };
        let Some(at) = at else { return (0, 0) };
        self.buf.select(at..at + needle.len());
        let (mut index, mut total) = (0, 0);
        for (start, _) in text.match_indices(&needle) {
            total += 1;
            if start <= at {
                index = total;
            }
        }
        // A wrap can land inside a match that overlaps the one before it, which `match_indices` skips.
        (index.max(total.min(1)), total)
    }

    /// The bytes of the matches of the last `find` on rows `from..to`, without the selected one. Only that part of the
    /// text is searched, so a redraw costs the same in a long script.
    pub fn matches(&self, from: usize, to: usize) -> Vec<Range<usize>> {
        let mut rows = self.wrapped.rows(from, to);
        let Some(first) = rows.next() else { return Vec::new() };
        if self.needle.is_empty() {
            return Vec::new();
        }
        let (last_line, below) = rows
            .last()
            .map_or((first.line, first.bytes.end), |r| (r.line, r.bytes.end));
        // Whole lines, so overlapping matches ("--" in "----") fall where `find` steps; the box takes no line breaks.
        let start = self.wrapped.line_range(first.line).start;
        let end = self.wrapped.line_range(last_line).end;
        let selected = self.buf.selection();
        self.buf.text()[start..end]
            .to_ascii_lowercase()
            .match_indices(&self.needle)
            .map(|(i, m)| start + i..start + i + m.len())
            .filter(|r| r.end > first.bytes.start && r.start < below && selected.as_ref() != Some(r))
            .collect()
    }

    /// Writes `with` over the selected match (when the selection is one) and selects the next.
    pub fn replace(&mut self, needle: &str, with: &str) -> (usize, usize) {
        let selected = self.buf.selection();
        if selected.is_some_and(|r| self.buf.text()[r].eq_ignore_ascii_case(needle)) {
            // `insert` ignores an empty string.
            if with.is_empty() {
                self.buf.delete(false);
            } else {
                self.buf.insert(with);
            }
            self.sync();
        }
        self.find(needle, true, false)
    }

    /// Replaces every match as one undo step, and returns how many there were.
    pub fn replace_all(&mut self, needle: &str, with: &str) -> usize {
        if needle.is_empty() {
            return 0;
        }
        let text = self.buf.text();
        let (mut new, mut last, mut count) = (String::new(), 0, 0);
        for (at, _) in text.to_ascii_lowercase().match_indices(&needle.to_ascii_lowercase()) {
            new.push_str(&text[last..at]);
            new.push_str(with);
            last = at + needle.len();
            count += 1;
        }
        if count == 0 {
            return 0;
        }
        new.push_str(&text[last..]);
        let caret = self.buf.cursor();
        self.buf.select_all();
        if new.is_empty() {
            self.buf.delete(false);
        } else {
            self.buf.insert(&new);
        }
        // Back near where the person was, not at the end of the script.
        self.buf.set_cursor(caret, false);
        self.sync();
        count
    }

    /// Colors the text as the file `name` says (its extension). Call it again when the grammars have loaded.
    pub fn set_name(&mut self, name: &str) {
        self.name = name.to_string();
        self.highlighter = Highlighter::new(name);
    }

    /// The grammars have finished loading: make the highlighter for the name given before.
    pub fn grammars_loaded(&mut self) {
        self.highlighter = Highlighter::new(&self.name);
    }

    /// The colored runs of the rows `from..to`, in order. Without a grammar every row is one plain run.
    pub fn spans(&mut self, from: usize, to: usize) -> Vec<RowSpan> {
        let Self {
            buf,
            wrapped,
            highlighter,
            ..
        } = self;
        let rows: Vec<Row> = wrapped.rows(from, to).collect();
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Vec::new();
        };
        let tokens = highlighter
            .as_mut()
            .map(|h| h.lines(buf.text(), first.line..last.line + 1, |l| wrapped.line_range(l)))
            .unwrap_or_default();
        let text = wrapped.text();
        let mut out = Vec::new();
        for row in &rows {
            let line_start = wrapped.line_range(row.line).start;
            let mut col = 0;
            let mut emit = |bytes: Range<usize>, role: Role| {
                if bytes.is_empty() {
                    return;
                }
                let s = &text[bytes];
                out.push(RowSpan {
                    row: row.row,
                    col,
                    // A tab is one column here; the arrow keeps it from reading as a single space.
                    text: s.replace('\t', "→"),
                    role,
                });
                col += s.chars().count();
            };
            match tokens.get(row.line - first.line) {
                None => emit(row.bytes.clone(), Role::Plain),
                Some(line_tokens) => {
                    let mut at = row.bytes.start;
                    for (range, role) in line_tokens {
                        let (s, e) = (line_start + range.start, line_start + range.end);
                        let (s, e) = (s.max(row.bytes.start), e.min(row.bytes.end));
                        if s >= e {
                            continue;
                        }
                        emit(at..s, Role::Plain);
                        emit(s..e, *role);
                        at = e;
                    }
                    emit(at..row.bytes.end, Role::Plain);
                }
            }
        }
        out
    }

    pub fn wrapped(&self) -> &Wrapped {
        &self.wrapped
    }

    /// Wraps at a new width. Nothing happens when it did not change.
    pub fn set_cols(&mut self, cols: usize) {
        if cols.max(1) != self.cols {
            self.cols = cols.max(1);
            self.sync();
        }
    }

    /// Replaces the whole text and forgets the history (the snapshot fixtures use it).
    pub fn load(&mut self, text: &str) {
        let indent_width = self.buf.indent_width;
        self.buf = Buffer::new(text);
        self.buf.indent_width = indent_width;
        self.sync();
    }

    fn sync(&mut self) {
        self.wrapped.update(self.buf.text(), self.cols);
        if let Some(h) = &mut self.highlighter {
            h.invalidate_from(self.wrapped.changed_from());
        }
    }

    /// Visual row and column of the caret.
    pub fn caret(&self) -> (usize, usize) {
        self.wrapped.locate(self.buf.cursor())
    }

    pub fn insert(&mut self, s: &str) {
        self.buf.insert(s);
        self.sync();
    }

    /// A key that is not text. True when the editor used it, so the window does not.
    /// `page_rows` is how many rows a screen holds.
    pub fn key(&mut self, key: Key, m: Mods, page_rows: usize) -> bool {
        if m.alt {
            return false;
        }
        let b = &mut self.buf;
        match key {
            Key::Left | Key::Right => {
                let left = key == Key::Left;
                let sel = b.selection();
                let target = match (sel, m.shift, m.ctrl) {
                    // A selection collapses to the side the arrow points at.
                    (Some(r), false, false) => {
                        if left {
                            r.start
                        } else {
                            r.end
                        }
                    }
                    _ if left && m.ctrl => b.word_start(b.cursor()),
                    _ if m.ctrl => b.word_end(b.cursor()),
                    _ if left => b.prev_char(b.cursor()),
                    _ => b.next_char(b.cursor()),
                };
                b.set_cursor(target, m.shift);
            }
            Key::Up => self.vertical(-1, m.shift),
            Key::Down => self.vertical(1, m.shift),
            Key::PageUp => self.vertical(-(page_rows.max(2) as isize - 1), m.shift),
            Key::PageDown => self.vertical(page_rows.max(2) as isize - 1, m.shift),
            Key::Home | Key::End => {
                let home = key == Key::Home;
                let target = if m.ctrl {
                    if home { 0 } else { b.text().len() }
                } else {
                    let (row, _) = self.wrapped.locate(b.cursor());
                    self.wrapped.offset_at(row, if home { 0 } else { usize::MAX })
                };
                self.buf.set_cursor(target, m.shift);
            }
            Key::Backspace => b.backspace(m.ctrl),
            Key::Delete => b.delete(m.ctrl),
            Key::Enter => b.newline(),
            Key::Tab => {
                if m.ctrl {
                    return false;
                }
                b.indent(m.shift);
            }
        }
        self.sync();
        true
    }

    fn vertical(&mut self, delta: isize, extend: bool) {
        let (row, col) = self.wrapped.locate(self.buf.cursor());
        let want = self.buf.want_col().unwrap_or(col);
        let target = row as isize + delta;
        if target < 0 {
            self.buf.set_cursor(0, extend);
        } else if target as usize >= self.wrapped.total_rows() {
            self.buf.set_cursor(self.buf.text().len(), extend);
        } else {
            let at = self.wrapped.offset_at(target as usize, want);
            self.buf.set_cursor_keep_col(at, extend, want);
        }
    }

    /// Ctrl+`letter` (lower case). Cut and Copy with nothing selected take the whole line, like most code editors.
    pub fn shortcut(&mut self, letter: char, shift: bool) -> Shortcut {
        let whole_line = |b: &Buffer| b.line_range(b.cursor());
        let out = match letter {
            'a' => {
                self.buf.select_all();
                Shortcut::Handled
            }
            'c' => {
                let range = self.buf.selection().unwrap_or_else(|| whole_line(&self.buf));
                Shortcut::Copy(self.buf.text()[range].to_string())
            }
            'x' => {
                if self.buf.selection().is_none() {
                    let range = whole_line(&self.buf);
                    self.buf.select(range);
                }
                self.buf.cut().map_or(Shortcut::Handled, Shortcut::Copy)
            }
            'v' => return Shortcut::Paste,
            'z' if shift => self.history(Buffer::redo),
            'z' => self.history(Buffer::undo),
            'y' => self.history(Buffer::redo),
            _ => return Shortcut::Ignored,
        };
        self.sync();
        out
    }

    fn history(&mut self, step: fn(&mut Buffer) -> bool) -> Shortcut {
        step(&mut self.buf);
        Shortcut::Handled
    }

    /// A mouse press on `row`/`col`. `clicks` is 1, 2 (a word) or 3 (the line).
    pub fn press(&mut self, row: usize, col: usize, shift: bool, clicks: u8) {
        let at = self.wrapped.offset_at(row, col);
        match clicks {
            2 => self.buf.select(self.buf.word_at(at)),
            3 if !self.buf.text().is_empty() => self.buf.select(self.buf.line_range(at)),
            _ => self.buf.set_cursor(at, shift),
        }
    }

    /// The mouse moved with the button down: the selection follows.
    pub fn drag(&mut self, row: usize, col: usize) {
        self.buf.set_cursor(self.wrapped.offset_at(row, col), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        shift: false,
        alt: false,
    };
    const SHIFT: Mods = Mods {
        ctrl: false,
        shift: true,
        alt: false,
    };
    const CTRL: Mods = Mods {
        ctrl: true,
        shift: false,
        alt: false,
    };

    /// An editor wrapped at `cols` columns with the caret at byte `cursor`.
    fn editor(text: &str, cols: usize, cursor: usize) -> Editor {
        let mut e = Editor::new(text, cols);
        e.buf.set_cursor(cursor, false);
        e
    }

    #[test]
    fn up_and_down_move_by_visual_rows_and_remember_the_column() {
        // Rows at 5 columns: "aaaa " "bbbb" | "c" | "dddd" "d"
        let mut e = editor("aaaa bbbb\nc\ndddd d", 5, 3);
        e.key(Key::Down, NONE, 10);
        assert_eq!(e.caret(), (1, 3), "second row of the same line");
        e.key(Key::Down, NONE, 10);
        assert_eq!(e.caret(), (2, 1), "short line: the end of it");
        e.key(Key::Down, NONE, 10);
        assert_eq!(e.caret(), (3, 3), "the column comes back");
        e.key(Key::Up, NONE, 10);
        e.key(Key::Up, NONE, 10);
        e.key(Key::Up, NONE, 10);
        assert_eq!(e.caret(), (0, 3));
        e.key(Key::Up, NONE, 10);
        assert_eq!(e.buf.cursor(), 0, "up on the first row goes to the start");
        e.buf.set_cursor(e.buf.text().len(), false);
        e.key(Key::Down, NONE, 10);
        assert_eq!(e.buf.cursor(), e.buf.text().len());
    }

    #[test]
    fn shift_with_an_arrow_selects_and_a_plain_arrow_collapses() {
        let mut e = editor("hello world", 80, 0);
        e.key(Key::Right, SHIFT, 10);
        e.key(Key::Right, SHIFT, 10);
        assert_eq!(e.buf.selection(), Some(0..2));
        e.key(Key::Right, NONE, 10);
        assert_eq!(
            (e.buf.selection(), e.buf.cursor()),
            (None, 2),
            "collapsed to the right end"
        );
        e.key(Key::Right, CTRL, 10);
        assert_eq!(e.buf.cursor(), 5);
        e.key(Key::Left, CTRL, 10);
        assert_eq!(e.buf.cursor(), 0);
    }

    #[test]
    fn home_and_end_stay_on_the_visual_row_and_ctrl_goes_to_the_ends() {
        let mut e = editor("aaaa bbbb cc", 5, 7);
        // Rows: "aaaa " "bbbb " "cc"
        e.key(Key::Home, NONE, 10);
        assert_eq!(e.buf.cursor(), 5);
        e.key(Key::End, NONE, 10);
        assert_eq!(e.buf.cursor(), 9, "before the space that hangs at the end of the row");
        e.key(Key::End, CTRL, 10);
        assert_eq!(e.buf.cursor(), 12);
        e.key(Key::Home, CTRL, 10);
        assert_eq!(e.buf.cursor(), 0);
    }

    #[test]
    fn page_down_moves_a_screen_less_one_row() {
        let text = (0..50).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
        let mut e = editor(&text, 80, 0);
        e.key(Key::PageDown, NONE, 10);
        assert_eq!(e.caret().0, 9);
        e.key(Key::PageUp, NONE, 10);
        assert_eq!(e.caret().0, 0);
    }

    #[test]
    fn editing_keys_re_wrap_the_text() {
        let mut e = editor("aaaa", 5, 4);
        e.insert(" bbbb");
        assert_eq!(e.wrapped().total_rows(), 2);
        e.key(Key::Backspace, CTRL, 10);
        assert_eq!(e.wrapped().total_rows(), 1);
        e.key(Key::Enter, NONE, 10);
        assert_eq!(e.wrapped().total_rows(), 2);
        assert_eq!(e.caret(), (1, 0));
    }

    #[test]
    fn a_narrower_window_wraps_again_and_the_caret_follows_the_text() {
        let mut e = editor("aaaa bbbb", 20, 7);
        assert_eq!(e.caret(), (0, 7));
        e.set_cols(5);
        assert_eq!(e.caret(), (1, 2));
    }

    #[test]
    fn alt_keys_are_left_to_the_window() {
        let mut e = editor("x", 80, 0);
        assert!(!e.key(Key::Left, Mods { alt: true, ..NONE }, 10));
        assert!(!e.key(Key::Tab, CTRL, 10));
    }

    #[test]
    fn clipboard_shortcuts_copy_cut_and_paste() {
        let mut e = editor("one\ntwo\n", 80, 5);
        assert_eq!(
            e.shortcut('c', false),
            Shortcut::Copy("two\n".into()),
            "no selection: the line"
        );
        e.buf.select(0..3);
        assert_eq!(e.shortcut('x', false), Shortcut::Copy("one".into()));
        assert_eq!(e.buf.text(), "\ntwo\n");
        assert_eq!(
            e.shortcut('x', false),
            Shortcut::Copy("\n".into()),
            "cut with no selection: the line"
        );
        assert_eq!(e.buf.text(), "two\n");
        assert_eq!(e.shortcut('v', false), Shortcut::Paste);
        assert_eq!(e.shortcut('q', false), Shortcut::Ignored);
    }

    #[test]
    fn undo_and_redo_shortcuts_re_wrap() {
        let mut e = editor("ab", 80, 2);
        e.insert("\n");
        assert_eq!(e.wrapped().total_rows(), 2);
        assert_eq!(e.shortcut('z', false), Shortcut::Handled);
        assert_eq!(e.wrapped().total_rows(), 1);
        e.shortcut('z', true);
        assert_eq!(e.wrapped().total_rows(), 2);
        e.shortcut('z', false);
        e.shortcut('y', false);
        assert_eq!(e.buf.text(), "ab\n");
    }

    fn runs(spans: &[RowSpan]) -> Vec<(usize, usize, &str, Role)> {
        spans.iter().map(|s| (s.row, s.col, s.text.as_str(), s.role)).collect()
    }

    #[test]
    fn without_a_grammar_each_row_is_one_plain_run() {
        let mut e = editor("aaaa bbbb\n\ncc", 5, 0);
        // Rows: "aaaa " "bbbb" | "" | "cc"; the empty row has nothing to draw.
        let spans = e.spans(0, 9);
        assert_eq!(
            runs(&spans),
            [
                (0, 0, "aaaa ", Role::Plain),
                (1, 0, "bbbb", Role::Plain),
                (3, 0, "cc", Role::Plain)
            ]
        );
    }

    #[test]
    fn colored_runs_follow_the_wrap_and_know_their_column() {
        crate::highlight::syntax_set_for_tests();
        let mut e = editor("-- Hi there friend", 8, 0);
        e.set_name("query.sql");
        let spans = e.spans(0, 9);
        // Rows "-- Hi " | "there " | "friend": words move whole to the next row and the comment color follows the text
        // across the breaks.
        assert_eq!(
            runs(&spans),
            [
                (0, 0, "-- Hi ", Role::Muted),
                (1, 0, "there ", Role::Muted),
                (2, 0, "friend", Role::Muted)
            ]
        );
        // An edit on the first line re-colors it.
        e.buf.set_cursor(0, false);
        e.insert("x");
        assert_eq!(runs(&e.spans(0, 1))[0].3, Role::Plain);
    }

    #[test]
    fn select_all_selects_everything() {
        let mut e = editor("abc\ndef", 80, 0);
        e.shortcut('a', false);
        assert_eq!(e.buf.selection(), Some(0..7));
    }

    #[test]
    fn clicks_place_the_caret_select_a_word_and_a_line() {
        let mut e = editor("hello world\nsecond", 80, 0);
        e.press(0, 8, false, 1);
        assert_eq!(e.buf.cursor(), 8);
        e.press(0, 8, true, 1);
        assert_eq!(e.buf.selection(), None, "shift-click on the caret selects nothing");
        e.press(0, 0, false, 1);
        e.press(0, 8, true, 1);
        assert_eq!(e.buf.selection(), Some(0..8));
        e.press(0, 8, false, 2);
        assert_eq!(e.buf.selection(), Some(6..11));
        e.press(0, 8, false, 3);
        assert_eq!(e.buf.selection(), Some(0..12));
        e.press(1, 2, false, 1);
        e.drag(0, 3);
        assert_eq!(e.buf.selection(), Some(3..14));
    }

    #[test]
    fn find_steps_wraps_and_ignores_ascii_case() {
        let mut e = editor("two TWO", 80, 0);
        assert_eq!(e.find("TWO", true, true), (1, 2));
        assert_eq!(e.find("two", true, false), (2, 2));
        assert_eq!(e.find("two", true, false), (1, 2), "wraps");
        assert_eq!(e.find("two", false, false), (2, 2), "wraps backwards");
        assert_eq!(e.matches(0, 5).len(), 1, "all but the selected one");
        assert_eq!(e.find("zzz", true, true), (0, 0));
        assert_eq!(e.find("", true, true), (0, 0));
    }

    #[test]
    fn replace_writes_only_over_a_match_and_goes_to_the_next() {
        let mut e = editor("a b a", 80, 0);
        assert_eq!(e.replace("a", "xx"), (1, 2), "nothing selected yet: only finds");
        assert_eq!(e.buf.text(), "a b a");
        assert_eq!(e.replace("a", "xx"), (1, 1));
        assert_eq!(e.buf.text(), "xx b a");
        e.replace("a", "");
        assert_eq!(e.buf.text(), "xx b ");
    }

    #[test]
    fn replace_all_is_one_undo_step() {
        let mut e = editor("é a A é", 80, 0);
        assert_eq!(e.replace_all("a", "aa"), 2);
        assert_eq!(e.buf.text(), "é aa aa é");
        e.buf.undo();
        assert_eq!(e.buf.text(), "é a A é");
        assert_eq!(e.replace_all("zz", "y"), 0);
        assert_eq!(e.replace_all("é a A é", ""), 1);
        assert_eq!(e.buf.text(), "");
    }

    #[test]
    fn triple_click_in_an_empty_text_does_not_select_anything() {
        let mut e = editor("", 80, 0);
        e.press(0, 0, false, 3);
        assert_eq!(e.buf.selection(), None);
    }
}

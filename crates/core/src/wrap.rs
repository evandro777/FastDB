//! Soft wrap of a monospace text into visual rows, the same way Slint's TextInput breaks it (UAX #14 break
//! opportunities, trailing spaces hang past the edge, a word longer than a row breaks anywhere). The editor draws its
//! colored text itself, so these rows must match the ones Slint lays out under it.
//! shortcut: every char is one column, so a glyph from a fallback font (CJK, emoji) can drift; upgrade with `unicode-width`.
use std::ops::Range;

use unicode_linebreak::linebreaks;

/// Byte ranges (relative to `line`) of the visual rows of one line without `\n`. An empty line is one empty row.
pub fn visual_rows(line: &str, cols: usize) -> Vec<Range<usize>> {
    let cols = cols.max(1);
    let mut rows = Vec::new();
    let (mut start, mut col, mut seg_start) = (0, 0, 0);
    for (end, _) in linebreaks(line) {
        let seg = &line[seg_start..end];
        let body = seg.trim_end_matches([' ', '\n']);
        let body_cols = body.chars().count();
        // The word does not fit what is left of this row: it moves to the next one whole (if it fits there at all).
        if col > 0 && col + body_cols > cols {
            rows.push(start..seg_start);
            start = seg_start;
            col = 0;
        }
        for (i, _) in seg.char_indices() {
            let at = seg_start + i;
            // Trailing spaces hang: they never start a new row.
            if i < body.len() && col == cols {
                rows.push(start..at);
                start = at;
                col = 0;
            }
            col += 1;
        }
        seg_start = end;
    }
    rows.push(start..line.len());
    rows
}

/// The rows of a whole text, kept between edits so typing only re-wraps the lines that changed.
#[derive(Default)]
pub struct Wrapped {
    text: String,
    cols: usize,
    /// Per line: its byte offset in `text` and its rows relative to that offset.
    lines: Vec<(usize, Vec<Range<usize>>)>,
    /// `first_row[i]` is the visual row where line `i` starts; the last entry is the total.
    first_row: Vec<usize>,
    /// The first line whose text differs from before the last `update` (the line count when nothing changed).
    changed_from: usize,
}

/// One visual row: the line it belongs to, whether it is that line's first or last row, and its bytes in the whole text.
pub struct Row {
    pub row: usize,
    pub line: usize,
    pub first: bool,
    pub last: bool,
    pub bytes: Range<usize>,
}

impl Wrapped {
    pub fn total_rows(&self) -> usize {
        self.first_row.last().copied().unwrap_or(0)
    }

    pub fn changed_from(&self) -> usize {
        self.changed_from
    }

    /// The bytes of line `line` without its line ending.
    pub fn line_range(&self, line: usize) -> Range<usize> {
        let start = self.lines[line].0;
        start..self.lines.get(line + 1).map_or(self.text.len(), |next| next.0 - 1)
    }

    /// Re-wraps after an edit or a change of width. Lines equal to the old ones at the start and at the end are kept.
    pub fn update(&mut self, text: &str, cols: usize) {
        let cols = cols.max(1);
        let old = std::mem::take(&mut self.text);
        let old_lines = std::mem::take(&mut self.lines);
        let starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let line_at = |t: &'_ str, s: &[usize], i: usize| -> std::ops::Range<usize> {
            s[i]..s.get(i + 1).map_or(t.len(), |n| n - 1)
        };
        let old_starts: Vec<usize> = old_lines.iter().map(|l| l.0).collect();
        let max = old_lines.len().min(starts.len());
        let (mut head, mut tail) = (0, 0);
        while head < max && old[line_at(&old, &old_starts, head)] == text[line_at(text, &starts, head)] {
            head += 1;
        }
        while tail < max - head
            && old[line_at(&old, &old_starts, old_lines.len() - 1 - tail)]
                == text[line_at(text, &starts, starts.len() - 1 - tail)]
        {
            tail += 1;
        }
        // What the colors depend on: the text only, so a change of width leaves it alone.
        self.changed_from = head;
        // A new width wraps every line again.
        if cols != self.cols {
            (head, tail) = (0, 0);
        }
        let mut lines = Vec::with_capacity(starts.len());
        let mut old_iter = old_lines.into_iter();
        lines.extend(old_iter.by_ref().take(head));
        let skipped = old_starts.len() - head - tail;
        old_iter.by_ref().take(skipped).for_each(drop);
        for i in head..starts.len() - tail {
            lines.push((0, visual_rows(&text[line_at(text, &starts, i)], cols)));
        }
        lines.extend(old_iter);
        let mut first_row = Vec::with_capacity(lines.len() + 1);
        let mut total = 0;
        for (i, line) in lines.iter_mut().enumerate() {
            line.0 = starts[i];
            first_row.push(total);
            total += line.1.len();
        }
        first_row.push(total);
        self.text = text.to_string();
        self.cols = cols;
        self.lines = lines;
        self.first_row = first_row;
    }

    /// The rows `from..to` (clamped to the text).
    pub fn rows(&self, from: usize, to: usize) -> impl Iterator<Item = Row> + '_ {
        let to = to.min(self.total_rows());
        let from = from.min(to);
        let first_line = self.first_row.partition_point(|&r| r <= from).saturating_sub(1);
        self.lines
            .iter()
            .enumerate()
            .skip(first_line)
            .flat_map(move |(line, (start, rows))| {
                let base = self.first_row[line];
                rows.iter().enumerate().map(move |(i, r)| Row {
                    row: base + i,
                    line,
                    first: i == 0,
                    last: i + 1 == rows.len(),
                    bytes: start + r.start..start + r.end,
                })
            })
            .skip_while(move |r| r.row < from)
            .take_while(move |r| r.row < to)
    }

    /// Visual row and column (in chars) of a byte offset, for the caret and the status bar.
    pub fn locate(&self, offset: usize) -> (usize, usize) {
        if self.lines.is_empty() {
            return (0, 0);
        }
        let line = self.lines.partition_point(|l| l.0 <= offset).saturating_sub(1);
        let (start, rows) = &self.lines[line];
        let rel = offset - start;
        let i = rows.partition_point(|r| r.end <= rel).min(rows.len() - 1);
        let col = self.text[start + rows[i].start..start + rel.max(rows[i].start)]
            .chars()
            .count();
        (self.first_row[line] + i, col)
    }

    /// The byte offset of column `col` (in chars) of visual row `row`; both are clamped to the text. The last column of a
    /// row that another row follows is not offered: that place is column 0 of the next row.
    pub fn offset_at(&self, row: usize, col: usize) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let row = row.min(self.total_rows() - 1);
        let line = self.first_row.partition_point(|&r| r <= row).saturating_sub(1);
        let (start, rows) = &self.lines[line];
        let i = row - self.first_row[line];
        let at = start + rows[i].start;
        let slice = &self.text[at..start + rows[i].end];
        let max = if i + 1 < rows.len() {
            slice.chars().count().saturating_sub(1)
        } else {
            slice.chars().count()
        };
        at + slice.char_indices().nth(col.min(max)).map_or(slice.len(), |(b, _)| b)
    }

    /// The parts of the selection `sel` that fall on rows `from..to`, as (row, first column, columns). A line break inside
    /// the selection is one column wide, so a selected empty line still shows.
    pub fn selection_rects(&self, sel: Range<usize>, from: usize, to: usize) -> Vec<(usize, usize, usize)> {
        let mut out = Vec::new();
        // A caret is not a selection.
        if sel.start >= sel.end {
            return out;
        }
        for r in self.rows(from, to) {
            let Range { start: rs, end: re } = r.bytes;
            let newline = r.last && re < self.text.len() && sel.start <= re && sel.end > re;
            if !(newline || sel.end > rs && sel.start < re) {
                continue;
            }
            let (s, e) = (sel.start.clamp(rs, re), sel.end.clamp(rs, re));
            let col = self.text[rs..s].chars().count();
            out.push((r.row, col, self.text[s..e].chars().count() + usize::from(newline)));
        }
        out
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(line: &str, cols: usize) -> Vec<&str> {
        visual_rows(line, cols).into_iter().map(|r| &line[r]).collect()
    }

    #[test]
    fn short_line_is_one_row_and_empty_line_is_one_empty_row() {
        assert_eq!(rows("hello", 10), ["hello"]);
        assert_eq!(rows("", 10), [""]);
    }

    #[test]
    fn words_move_whole_to_the_next_row() {
        assert_eq!(rows("aaa bbb ccc", 6), ["aaa ", "bbb ", "ccc"]);
        // "aaa bbb" is exactly 7 columns and the space after it hangs.
        assert_eq!(rows("aaa bbb ccc", 7), ["aaa bbb ", "ccc"]);
    }

    #[test]
    fn a_word_that_just_fits_stays_and_trailing_spaces_hang() {
        assert_eq!(rows("abcd   efgh", 4), ["abcd   ", "efgh"]);
        assert_eq!(rows("abcd", 4), ["abcd"]);
    }

    #[test]
    fn a_word_longer_than_a_row_breaks_anywhere_after_moving_to_its_own_row() {
        assert_eq!(rows("hi abcdefghij", 4), ["hi ", "abcd", "efgh", "ij"]);
        assert_eq!(rows("abcdefghij", 4), ["abcd", "efgh", "ij"]);
    }

    #[test]
    fn hyphens_and_slashes_are_break_opportunities() {
        assert_eq!(rows("a-b-c-d", 4), ["a-b-", "c-d"]);
    }

    #[test]
    fn rows_cover_the_whole_line_without_gaps() {
        let line = "The quick brown fox   jumps over the lazy dog, again and again — ééé";
        for cols in 1..30 {
            let r = visual_rows(line, cols);
            assert_eq!(r.first().unwrap().start, 0);
            assert_eq!(r.last().unwrap().end, line.len());
            assert!(r.windows(2).all(|w| w[0].end == w[1].start), "cols {cols}");
        }
    }

    fn wrapped(text: &str, cols: usize) -> Wrapped {
        let mut w = Wrapped::default();
        w.update(text, cols);
        w
    }

    #[test]
    fn rows_are_numbered_across_lines() {
        let w = wrapped("aaa bbb\n\nccc", 4);
        assert_eq!(w.total_rows(), 4);
        let got: Vec<_> = w.rows(0, 99).map(|r| (r.line, r.first, &w.text()[r.bytes])).collect();
        assert_eq!(
            got,
            [(0, true, "aaa "), (0, false, "bbb"), (1, true, ""), (2, true, "ccc")]
        );
        let window: Vec<_> = w.rows(1, 3).map(|r| r.line).collect();
        assert_eq!(window, [0, 1]);
    }

    #[test]
    fn an_edit_gives_the_same_rows_as_wrapping_from_scratch() {
        let before = "one two three\nfour five six seven\neight\nnine ten";
        let edits = [
            "one two three\nfour FIVE six seven\neight\nnine ten",
            "one two three\nfour five six seven\nextra line here\neight\nnine ten",
            "one two three\nnine ten",
            "",
            "one two three\nfour five six seven\neight\nnine ten\n",
        ];
        for after in edits {
            let mut w = wrapped(before, 6);
            w.update(after, 6);
            let fresh = wrapped(after, 6);
            let a: Vec<_> = w.rows(0, 999).map(|r| (r.line, r.bytes)).collect();
            let b: Vec<_> = fresh.rows(0, 999).map(|r| (r.line, r.bytes)).collect();
            assert_eq!(a, b, "{after:?}");
            assert_eq!(w.total_rows(), fresh.total_rows());
        }
    }

    #[test]
    fn offset_at_is_the_inverse_of_locate_and_clamps() {
        let w = wrapped("aaa bbb\nccc\n\nddddd", 4);
        // Rows: "aaa " "bbb" | "ccc" | "" | "dddd" "d".
        for offset in [0, 2, 4, 6, 7, 8, 11, 12, 13, 16, 17, 18] {
            let (row, col) = w.locate(offset);
            assert_eq!(w.offset_at(row, col), offset, "offset {offset}");
        }
        // Past the end of a row: the end of the row, which for a wrapped row is its last char.
        assert_eq!(w.offset_at(0, 99), 3);
        assert_eq!(w.offset_at(1, 99), 7);
        assert_eq!(w.offset_at(99, 99), 18);
        assert_eq!(wrapped("", 4).offset_at(5, 5), 0);
    }

    #[test]
    fn selection_rects_cover_rows_and_line_breaks() {
        let w = wrapped("aaa bbb\n\nccc", 4);
        // Rows: "aaa " "bbb" | "" | "ccc". Select from the middle of "aaa" to the middle of "ccc".
        assert_eq!(
            w.selection_rects(1..10, 0, 9),
            [(0, 1, 3), (1, 0, 4), (2, 0, 1), (3, 0, 1)]
        );
        assert_eq!(w.selection_rects(5..6, 0, 9), [(1, 1, 1)]);
        assert!(w.selection_rects(3..3, 0, 9).is_empty());
        // Only the rows asked for.
        assert_eq!(w.selection_rects(0..12, 2, 3), [(2, 0, 1)]);
    }

    #[test]
    fn locate_gives_visual_row_and_column() {
        let w = wrapped("aaa bbb\nccc", 4);
        assert_eq!(w.locate(0), (0, 0));
        assert_eq!(w.locate(5), (1, 1));
        assert_eq!(w.locate(8), (2, 0));
        assert_eq!(w.locate(11), (2, 3));
    }
}

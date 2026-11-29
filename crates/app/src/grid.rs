//! The data behind the result grid: the rows as the server sent them, the edits not yet applied, and a Slint model
//! that builds a row only when the grid asks for it (a ListView asks for the ones in view), so 10 000 rows cost
//! nothing until they are scrolled to.
use std::{
    cell::{Cell as Cell32, RefCell},
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicI32, Ordering},
};

use fastdb_core::db::{
    Cell, Kind, RowSet,
    edits::{RowEdit, TableRef},
};
use slint::{Model, ModelNotify, ModelRc, ModelTracker, SharedString, VecModel};

use crate::{GridCell, GridColumn, GridRow};

/// Rows looked at to size the columns and to tell numbers from text.
const SAMPLE: usize = 200;
const SHOWN_CHARS: usize = 500;
/// Space for the gutter (row number or change mark) at the left of the grid.
pub const GUTTER: f32 = 48.0;

pub struct RowsData {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// Set when this is a table that can be edited (it has a primary key).
    pub table: Option<TableRef>,
    /// The engine, to quote names in the Apply preview.
    pub kind: Kind,
    /// More rows existed than were read.
    pub truncated: bool,
    widths: Vec<f32>,
    right: Vec<bool>,
}

impl RowsData {
    pub fn new(set: RowSet, table: Option<TableRef>, kind: Kind) -> Self {
        let sample = &set.rows[..set.rows.len().min(SAMPLE)];
        let mut widths = Vec::new();
        let mut right = Vec::new();
        for (c, name) in set.columns.iter().enumerate() {
            let longest = sample
                .iter()
                .filter_map(|r| r[c].as_deref())
                .map(|v| v.chars().take(60).count())
                .chain([name.chars().count()])
                .max()
                .unwrap_or(0);
            widths.push((longest as f32 * 7.6 + 24.0).clamp(72.0, 380.0));
            // A column is right-aligned when everything in it is a number, so digits line up.
            let mut values = sample.iter().filter_map(|r| r[c].as_deref()).peekable();
            right.push(values.peek().is_some() && values.all(|v| v.parse::<f64>().is_ok()));
        }
        Self {
            columns: set.columns,
            rows: set.rows,
            truncated: set.truncated,
            table,
            kind,
            widths,
            right,
        }
    }

    pub fn grid_columns(&self) -> ModelRc<GridColumn> {
        let mut x = GUTTER;
        let cols: Vec<GridColumn> = self
            .columns
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let col = GridColumn {
                    name: name.into(),
                    width: self.widths[i],
                    right: self.right[i],
                    locked: self.table.as_ref().is_some_and(|t| t.is_locked(i)),
                    x,
                };
                x += self.widths[i];
                col
            })
            .collect();
        ModelRc::new(VecModel::from(cols))
    }

    pub fn content_width(&self) -> f32 {
        GUTTER + self.widths.iter().sum::<f32>()
    }
}

/// What the person changed and has not applied. Nothing reaches the database until Apply.
#[derive(Default)]
pub struct Edits {
    /// row -> column -> new value, for rows that came from the server.
    changes: BTreeMap<usize, BTreeMap<usize, Cell>>,
    /// New rows, shown after the real ones: the values, and which columns the person filled in. The others are left
    /// out of the INSERT so the table's defaults apply.
    inserted: Vec<(Vec<Cell>, BTreeSet<usize>)>,
    deleted: BTreeSet<usize>,
}

fn next_serial() -> i32 {
    static SERIAL: AtomicI32 = AtomicI32::new(1);
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

pub struct GridModel {
    /// Tells one result from another: the window closes a cell editor opened under a different number.
    serial: Cell32<i32>,
    pub data: RowsData,
    edits: RefCell<Edits>,
    notify: ModelNotify,
}

impl GridModel {
    pub fn new(data: RowsData) -> Self {
        Self {
            serial: Cell32::new(next_serial()),
            data,
            edits: RefCell::default(),
            notify: ModelNotify::default(),
        }
    }

    pub fn serial(&self) -> i32 {
        self.serial.get()
    }

    /// A new number closes an open cell editor, whose value was just taken from outside it.
    pub fn renumber(&self) {
        self.serial.set(next_serial());
    }

    pub fn editable(&self) -> bool {
        self.data.table.as_ref().is_some_and(|t| !t.pk.is_empty())
    }

    /// Rows changed, added or deleted: what Apply would run.
    pub fn pending(&self) -> usize {
        let e = self.edits.borrow();
        e.changes.keys().filter(|r| !e.deleted.contains(r)).count() + e.inserted.len() + e.deleted.len()
    }

    /// The value shown in a cell: the edited one if there is one.
    pub fn cell(&self, row: usize, col: usize) -> Option<Cell> {
        let e = self.edits.borrow();
        let n = self.data.rows.len();
        if row >= n {
            return e.inserted.get(row - n).and_then(|(values, _)| values.get(col)).cloned();
        }
        match e.changes.get(&row).and_then(|c| c.get(&col)) {
            Some(v) => Some(v.clone()),
            None => self.data.rows.get(row).and_then(|r| r.get(col)).cloned(),
        }
    }

    pub fn set_cell(&self, row: usize, col: usize, value: Cell) {
        let n = self.data.rows.len();
        if self.data.table.as_ref().is_some_and(|t| t.is_locked(col)) {
            return;
        }
        {
            let mut e = self.edits.borrow_mut();
            if row >= n {
                if let Some((values, set)) = e.inserted.get_mut(row - n)
                    && let Some(cell) = values.get_mut(col)
                {
                    *cell = value;
                    set.insert(col);
                }
            } else if e.deleted.contains(&row) {
                return;
            } else if self.data.rows[row][col] == value {
                // Typing the old value back is no change.
                if let Some(cols) = e.changes.get_mut(&row) {
                    cols.remove(&col);
                    if cols.is_empty() {
                        e.changes.remove(&row);
                    }
                }
            } else {
                e.changes.entry(row).or_default().insert(col, value);
            }
        }
        self.notify.row_changed(row);
    }

    pub fn add_row(&self) -> usize {
        let at = self.data.rows.len() + {
            let mut e = self.edits.borrow_mut();
            e.inserted.push((vec![None; self.data.columns.len()], BTreeSet::new()));
            e.inserted.len() - 1
        };
        self.notify.row_added(at, 1);
        at
    }

    /// A row from the server is marked for deletion; a new row that was never applied just goes away.
    pub fn delete_row(&self, row: usize) {
        let n = self.data.rows.len();
        if row >= n {
            let gone = {
                let mut e = self.edits.borrow_mut();
                (row - n < e.inserted.len()).then(|| e.inserted.remove(row - n))
            };
            if gone.is_some() {
                self.notify.row_removed(row, 1);
            }
        } else {
            self.edits.borrow_mut().deleted.insert(row);
            self.notify.row_changed(row);
        }
    }

    pub fn discard(&self) {
        *self.edits.borrow_mut() = Edits::default();
        self.notify.reset();
    }

    pub fn is_deleted(&self, row: usize) -> bool {
        self.edits.borrow().deleted.contains(&row)
    }

    /// The edits in the form the statement builder takes. Deletes come first, so a new or changed row may take the key
    /// of a deleted one.
    pub fn edit_list(&self) -> Vec<RowEdit> {
        let e = self.edits.borrow();
        let mut out: Vec<RowEdit> = e
            .deleted
            .iter()
            .map(|&r| RowEdit::Delete {
                orig: self.data.rows[r].clone(),
            })
            .collect();
        for (&row, cols) in &e.changes {
            if !e.deleted.contains(&row) {
                out.push(RowEdit::Update {
                    orig: self.data.rows[row].clone(),
                    changes: cols.iter().map(|(&c, v)| (c, v.clone())).collect(),
                });
            }
        }
        out.extend(
            e.inserted
                .iter()
                .map(|(values, set)| RowEdit::Insert(set.iter().map(|&c| (c, values[c].clone())).collect())),
        );
        out
    }

    fn marker_and_changes(&self, row: usize) -> (i32, Vec<usize>) {
        let e = self.edits.borrow();
        if row >= self.data.rows.len() {
            (1, Vec::new())
        } else if e.deleted.contains(&row) {
            (2, Vec::new())
        } else if let Some(c) = e.changes.get(&row) {
            (3, c.keys().copied().collect())
        } else {
            (0, Vec::new())
        }
    }
}

impl Model for GridModel {
    type Data = GridRow;

    fn row_count(&self) -> usize {
        self.data.rows.len() + self.edits.borrow().inserted.len()
    }

    fn row_data(&self, row: usize) -> Option<GridRow> {
        if row >= self.row_count() {
            return None;
        }
        let (marker, changed) = self.marker_and_changes(row);
        let cells: Vec<GridCell> = (0..self.data.columns.len())
            .map(|c| {
                let v = self.cell(row, c).flatten();
                GridCell {
                    null: v.is_none(),
                    // One line per cell: a line break or tab would draw outside the row. Such a value is edited in the
                    // big editor (see `on_edit_start`), which gets the real text, so this is for display only.
                    // Cut for drawing too: a cell can hold megabytes (a blob as hex), and only its start fits.
                    text: v.map_or_else(SharedString::default, |s| {
                        let shown: String = s.chars().take(SHOWN_CHARS).collect();
                        shown.replace(['\r', '\n', '\t'], " ").into()
                    }),
                    changed: changed.contains(&c),
                }
            })
            .collect();
        Some(GridRow {
            cells: ModelRc::new(VecModel::from(cells)),
            marker,
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(pk: bool) -> GridModel {
        let set = RowSet {
            columns: vec!["id".into(), "name".into(), "data".into()],
            rows: vec![
                vec![Some("1".into()), Some("Ana".into()), Some("<4 bytes>".into())],
                vec![Some("2".into()), None, None],
            ],
            truncated: false,
            binary: vec![false; 3],
        };
        let table = TableRef {
            db: "main".into(),
            table: "t".into(),
            columns: vec!["id".into(), "name".into(), "data".into()],
            pk: if pk { vec![0] } else { vec![] },
            // The last column is binary, to check that it cannot be edited.
            locked: vec![false, false, true],
            key_hidden: false,
            no_transaction: false,
            untyped_key: false,
        };
        GridModel::new(RowsData::new(set, Some(table), Kind::Sqlite))
    }

    #[test]
    fn a_line_break_shows_as_a_space_but_the_value_keeps_it() {
        let m = model(true);
        m.set_cell(0, 1, Some("a\r\nb\tc".into()));
        assert_eq!(m.row_data(0).unwrap().cells.row_data(1).unwrap().text, "a  b c");
        assert_eq!(m.cell(0, 1), Some(Some("a\r\nb\tc".into())));
    }

    #[test]
    fn numbers_align_right_and_text_left() {
        let m = model(true);
        assert_eq!(m.data.right, [true, false, false]);
    }

    #[test]
    fn an_edit_is_pending_until_it_is_typed_back() {
        let m = model(true);
        m.set_cell(0, 1, Some("Anna".into()));
        assert_eq!(m.pending(), 1);
        assert_eq!(m.row_data(0).unwrap().marker, 3);
        m.set_cell(0, 1, Some("Ana".into()));
        assert_eq!(m.pending(), 0, "the old value typed back is no change");
    }

    #[test]
    fn null_and_empty_are_different_cells() {
        let m = model(true);
        m.set_cell(0, 1, Some(String::new()));
        let row = m.row_data(0).unwrap();
        let cell = row.cells.row_data(1).unwrap();
        assert!(!cell.null);
        assert!(m.row_data(1).unwrap().cells.row_data(1).unwrap().null);
    }

    #[test]
    fn added_rows_deleted_rows_and_discard() {
        let m = model(true);
        let at = m.add_row();
        assert_eq!((at, m.row_count(), m.row_data(at).unwrap().marker), (2, 3, 1));
        m.delete_row(1);
        assert_eq!(m.row_data(1).unwrap().marker, 2);
        assert_eq!(m.pending(), 2);
        // Editing a deleted row does nothing; deleting a new row removes it.
        m.set_cell(1, 0, Some("9".into()));
        m.delete_row(at);
        assert_eq!((m.row_count(), m.pending()), (2, 1));
        m.discard();
        assert_eq!(m.pending(), 0);
    }

    #[test]
    fn deleting_a_changed_row_leaves_only_the_delete() {
        let m = model(true);
        m.set_cell(0, 1, Some("X".into()));
        m.delete_row(0);
        let edits = m.edit_list();
        assert_eq!(edits.len(), 1);
        assert!(matches!(edits[0], RowEdit::Delete { .. }));
    }

    #[test]
    fn each_column_knows_where_it_starts_so_the_keyboard_can_scroll_to_it() {
        let m = model(true);
        let cols = m.data.grid_columns();
        let (a, b, c) = (
            cols.row_data(0).unwrap(),
            cols.row_data(1).unwrap(),
            cols.row_data(2).unwrap(),
        );
        assert_eq!(a.x, GUTTER);
        assert_eq!(b.x, a.x + a.width);
        assert_eq!(c.x, b.x + b.width);
        assert_eq!(c.x + c.width, m.data.content_width());
    }

    #[test]
    fn a_binary_column_cannot_be_edited() {
        let m = model(true);
        m.set_cell(0, 2, Some("overwritten".into()));
        assert_eq!(m.pending(), 0);
        assert!(m.data.grid_columns().row_data(2).unwrap().locked);
    }

    #[test]
    fn an_added_row_lists_only_what_was_filled_in() {
        let m = model(true);
        let at = m.add_row();
        // Untouched: a default row. Then one cell set to a value, and one set to NULL on purpose.
        assert!(matches!(&m.edit_list()[0], RowEdit::Insert(v) if v.is_empty()));
        m.set_cell(at, 1, Some("Cy".into()));
        m.set_cell(at, 0, None);
        let RowEdit::Insert(v) = &m.edit_list()[0] else {
            panic!()
        };
        assert_eq!(v, &[(0, None), (1, Some("Cy".to_string()))]);
    }

    #[test]
    fn deletes_are_applied_before_inserts() {
        let m = model(true);
        m.add_row();
        m.delete_row(0);
        assert!(matches!(m.edit_list()[0], RowEdit::Delete { .. }));
    }

    #[test]
    fn only_a_table_with_a_key_is_editable() {
        assert!(model(true).editable());
        assert!(!model(false).editable());
    }
}

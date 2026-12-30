//! The data behind the result grid: the rows as the server sent them, the edits not yet applied, and a Slint model
//! that builds a row only when the grid asks for it (a ListView asks for the ones in view), so 10 000 rows cost
//! nothing until they are scrolled to.
use std::{
    cell::{Cell as Cell32, RefCell, RefMut},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
};

use fastdb_core::db::{
    Cell, CellRepr, Kind, RowSet,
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
    pub rows: Arc<Vec<Vec<Cell>>>,
    repr: Arc<Vec<Vec<CellRepr>>>,
    /// Set when this is a table that can be edited (it has a primary key).
    pub table: Option<TableRef>,
    /// The engine, to quote names in the Apply preview.
    pub kind: Kind,
    /// More rows existed than were read.
    pub truncated: bool,
    columns_model: Rc<VecModel<GridColumn>>,
}

impl RowsData {
    pub fn new(set: RowSet, table: Option<TableRef>, kind: Kind) -> Self {
        let sample = &set.rows[..set.rows.len().min(SAMPLE)];
        let mut x = GUTTER;
        let mut columns = Vec::new();
        for (c, name) in set.columns.iter().enumerate() {
            let mut lengths: Vec<_> = sample
                .iter()
                .filter_map(|r| r[c].as_deref())
                .map(|v| v.chars().take(SHOWN_CHARS).count())
                .collect();
            lengths.sort_unstable();
            let typical = lengths
                .get(lengths.len().saturating_sub(1) * 9 / 10)
                .copied()
                .unwrap_or(0);
            let width = column_width(typical.max(name.chars().count())).min(280.0);
            // A column is right-aligned when everything in it is a number, so digits line up.
            let mut values = sample.iter().filter_map(|r| r[c].as_deref()).peekable();
            let numeric = values.peek().is_some() && values.all(|v| v.parse::<f64>().is_ok());
            columns.push(GridColumn {
                name: name.into(),
                width,
                right: numeric,
                locked: table.as_ref().is_some_and(|t| t.is_locked(c)),
                binary: set.binary.get(c).copied().unwrap_or(false),
                x,
            });
            x += width;
        }
        Self {
            columns: set.columns,
            rows: Arc::new(set.rows),
            repr: Arc::new(set.repr),
            truncated: set.truncated,
            table,
            kind,
            columns_model: Rc::new(VecModel::from(columns)),
        }
    }

    pub fn grid_columns(&self) -> ModelRc<GridColumn> {
        self.columns_model.clone().into()
    }

    pub fn content_width(&self) -> f32 {
        self.columns_model
            .row_data(self.columns.len().saturating_sub(1))
            .map_or(GUTTER, |col| col.x + col.width)
    }

    fn resize_column(&self, index: usize, width: f32) {
        let Some(mut column) = self.columns_model.row_data(index) else {
            return;
        };
        let width = width.clamp(56.0, 960.0);
        let delta = width - column.width;
        if delta == 0.0 {
            return;
        }
        column.width = width;
        self.columns_model.set_row_data(index, column);
        for i in index + 1..self.columns.len() {
            if let Some(mut column) = self.columns_model.row_data(i) {
                column.x += delta;
                self.columns_model.set_row_data(i, column);
            }
        }
    }
}

fn column_width(chars: usize) -> f32 {
    (chars as f32 * 7.6 + 24.0).clamp(72.0, 960.0)
}

/// What the person changed and has not applied. Nothing reaches the database until Apply.
#[derive(Clone, Default)]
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
    edits: RefCell<Arc<Edits>>,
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

    pub fn resize_column(&self, index: usize, width: f32) {
        self.data.resize_column(index, width);
    }

    pub fn fit_column(&self, index: usize) {
        let Some(name) = self.data.columns.get(index) else {
            return;
        };
        let edits = self.edits.borrow();
        let longest = (0..self.row_count())
            .filter_map(|row| self.cell_ref(&edits, row, index).and_then(Cell::as_deref))
            .map(|value| value.chars().take(SHOWN_CHARS).count())
            .fold(name.chars().count().max(4), usize::max);
        drop(edits);
        self.resize_column(index, column_width(longest));
    }

    /// Rows changed, added or deleted: what Apply would run.
    pub fn pending(&self) -> usize {
        let e = self.edits.borrow();
        e.changes.keys().filter(|r| !e.deleted.contains(r)).count() + e.inserted.len() + e.deleted.len()
    }

    /// The value shown in a cell: the edited one if there is one.
    pub fn cell(&self, row: usize, col: usize) -> Option<Cell> {
        self.cell_ref(&self.edits.borrow(), row, col).cloned()
    }

    fn cell_ref<'a>(&'a self, e: &'a Edits, row: usize, col: usize) -> Option<&'a Cell> {
        let n = self.data.rows.len();
        if row >= n {
            return e.inserted.get(row - n).and_then(|(values, _)| values.get(col));
        }
        match e.changes.get(&row).and_then(|c| c.get(&col)) {
            Some(v) => Some(v),
            None => self.data.rows.get(row).and_then(|r| r.get(col)),
        }
    }

    pub fn csv_snapshot(&self) -> impl FnOnce(&std::path::Path) -> std::io::Result<()> + Send + use<> {
        let rows = self.data.rows.clone();
        let columns = self.data.columns.clone();
        let edits = self.edits.borrow().clone();
        move |path| {
            let existing = rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| (!edits.deleted.contains(&i)).then_some((row, edits.changes.get(&i))));
            let added = edits.inserted.iter().map(|(row, _)| (row, None));
            let rows = existing.chain(added).map(|(row, changes)| {
                row.iter()
                    .enumerate()
                    .map(move |(j, value)| changes.and_then(|c| c.get(&j)).unwrap_or(value).as_deref())
            });
            fastdb_core::csv::save_rows(path, &columns, rows)
        }
    }

    fn change_edits(&self) -> RefMut<'_, Edits> {
        RefMut::map(self.edits.borrow_mut(), Arc::make_mut)
    }

    pub fn uses_default(&self, row: usize, col: usize) -> bool {
        row.checked_sub(self.data.rows.len())
            .and_then(|i| {
                self.edits
                    .borrow()
                    .inserted
                    .get(i)
                    .map(|(_, filled)| !filled.contains(&col))
            })
            .unwrap_or(false)
    }

    pub fn set_cell(&self, row: usize, col: usize, value: Cell) {
        let n = self.data.rows.len();
        if self.data.table.as_ref().is_some_and(|t| t.is_locked(col)) {
            return;
        }
        {
            let mut e = self.change_edits();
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
            let mut e = self.change_edits();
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
                let mut e = self.change_edits();
                (row - n < e.inserted.len()).then(|| e.inserted.remove(row - n))
            };
            if gone.is_some() {
                self.notify.row_removed(row, 1);
            }
        } else {
            self.change_edits().deleted.insert(row);
            self.notify.row_changed(row);
        }
    }

    pub fn discard(&self) {
        *self.edits.borrow_mut() = Arc::default();
        self.notify.reset();
    }

    pub fn restore_row(&self, row: usize) {
        let removed = self.change_edits().deleted.remove(&row);
        if removed {
            self.notify.row_changed(row);
        }
    }

    pub fn revert_cell(&self, row: usize, col: usize) {
        if let Some(values) = self.data.rows.get(row) {
            if let Some(original) = values.get(col) {
                self.set_cell(row, col, original.clone());
            }
            return;
        }
        {
            let mut edits = self.change_edits();
            let Some((values, filled)) = edits.inserted.get_mut(row - self.data.rows.len()) else {
                return;
            };
            if !filled.remove(&col) {
                return;
            }
            values[col] = None;
        }
        self.notify.row_changed(row);
    }

    /// The edits in the form the statement builder takes. Deletes come first, so a new or changed row may take the key
    /// of a deleted one.
    pub fn edit_snapshot(&self) -> impl FnOnce() -> Vec<RowEdit> + Send + use<> {
        let rows = self.data.rows.clone();
        let storage = self.data.repr.clone();
        let edits = self.edits.borrow().clone();
        move || edits.edit_list(&rows, &storage)
    }

    #[cfg(test)]
    pub fn edit_list(&self) -> Vec<RowEdit> {
        self.edit_snapshot()()
    }
}

impl Edits {
    fn edit_list(&self, rows: &[Vec<Cell>], storage: &[Vec<CellRepr>]) -> Vec<RowEdit> {
        let e = self;
        let repr = |row| storage.get(row).cloned().unwrap_or_default();
        let mut out: Vec<RowEdit> = e
            .deleted
            .iter()
            .map(|&r| RowEdit::Delete {
                orig: rows[r].clone(),
                repr: repr(r),
            })
            .collect();
        for (&row, cols) in &e.changes {
            if !e.deleted.contains(&row) {
                out.push(RowEdit::Update {
                    orig: rows[row].clone(),
                    repr: repr(row),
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
}

impl GridModel {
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
        let e = self.edits.borrow();
        let inserted = row.checked_sub(self.data.rows.len()).and_then(|i| e.inserted.get(i));
        let cells: Vec<GridCell> = (0..self.data.columns.len())
            .map(|c| {
                let v = self.cell_ref(&e, row, c).and_then(Cell::as_deref);
                GridCell {
                    use_default: inserted.is_some_and(|(_, filled)| !filled.contains(&c)),
                    can_revert: changed.contains(&c) || inserted.is_some_and(|(_, filled)| filled.contains(&c)),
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
            repr: vec![],
        };
        let table = TableRef {
            db: "main".into(),
            table: "t".into(),
            columns: vec!["id".into(), "name".into(), "data".into()],
            pk: if pk { vec![0] } else { vec![] },
            original_columns: vec![0, 1, 2],
            // The last column is binary, to check that it cannot be edited.
            locked: vec![false, false, true],
            key_hidden: false,
            no_transaction: false,
            untyped_key: false,
            unsafe_key: false,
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
        let right: Vec<_> = m.data.grid_columns().iter().map(|column| column.right).collect();
        assert_eq!(right, [true, false, false]);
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
        assert!(m.row_data(at).unwrap().cells.row_data(1).unwrap().use_default);
        m.set_cell(at, 1, None);
        let cell = m.row_data(at).unwrap().cells.row_data(1).unwrap();
        assert!(cell.null && !cell.use_default);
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
        m.restore_row(0);
        assert!(matches!(m.edit_list()[0], RowEdit::Update { .. }));
        m.revert_cell(0, 1);
        assert!(m.edit_list().is_empty());
        let row = m.add_row();
        m.set_cell(row, 1, None);
        assert!(!m.uses_default(row, 1));
        m.revert_cell(row, 1);
        assert!(m.uses_default(row, 1));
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
        m.resize_column(1, b.width + 40.0);
        assert_eq!(cols.row_data(2).unwrap().x, c.x + 40.0);
        assert_eq!(m.data.content_width(), c.x + c.width + 40.0);

        m.set_cell(0, 1, Some("x".repeat(80)));
        m.fit_column(1);
        let fitted = cols.row_data(1).unwrap();
        assert_eq!(fitted.width, column_width(80));
        assert_eq!(cols.row_data(2).unwrap().x, fitted.x + fitted.width);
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

    #[test]
    fn csv_uses_the_edits_at_export_time() {
        let m = model(true);
        m.set_cell(0, 1, Some("Before".into()));
        m.delete_row(1);
        let row = m.add_row();
        m.set_cell(row, 1, Some("Added".into()));
        let save = m.csv_snapshot();
        m.discard();
        m.set_cell(0, 1, Some("After".into()));
        let path = std::env::temp_dir().join(format!("fastdb-export-snapshot-{}.csv", std::process::id()));
        save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "id,name,data\r\n1,Before,<4 bytes>\r\n,Added,\r\n"
        );
        std::fs::remove_file(path).unwrap();
    }
}

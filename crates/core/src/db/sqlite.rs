//! SQLite through rusqlite (the SQLite library is built in: no system dependency).
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, params_from_iter};

use super::{Cell, CellRepr, Column, Driver, Kind, Outcome, Result, RowSet, Stmt};

fn es(e: rusqlite::Error) -> String {
    e.to_string()
}

pub struct Sqlite {
    conn: Connection,
}

pub fn connect(path: &str) -> Result<Box<dyn Driver>> {
    if path.trim().is_empty() {
        return Err("Choose a database file.".into());
    }
    // Without SQLITE_OPEN_CREATE: a mistyped path must be an error, not a new empty database.
    let flags = OpenFlags::default() - OpenFlags::SQLITE_OPEN_CREATE;
    Ok(Box::new(Sqlite {
        conn: Connection::open_with_flags(path, flags).map_err(es)?,
    }))
}

fn cell(v: ValueRef) -> (Cell, CellRepr) {
    match v {
        ValueRef::Null => (None, CellRepr::Text),
        ValueRef::Integer(i) => (Some(i.to_string()), CellRepr::Integer),
        ValueRef::Real(f) => (Some(f.to_string()), CellRepr::Real),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => (Some(s.to_owned()), CellRepr::Text),
            Err(_) => (Some(super::hex(t)), CellRepr::InvalidText),
        },
        ValueRef::Blob(b) => (Some(super::hex(b)), CellRepr::Blob),
    }
}

impl Driver for Sqlite {
    fn databases(&mut self) -> Result<Vec<String>> {
        // "main" plus anything ATTACHed, but not the hidden "temp".
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM pragma_database_list ORDER BY seq")
            .map_err(es)?;
        let names = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(es)?;
        names.collect::<std::result::Result<_, _>>().map_err(es)
    }

    fn tables(&mut self, db: &str) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT name FROM {}.sqlite_master WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*' ORDER BY name",
            Kind::Sqlite.quote(db)
        );
        let mut stmt = self.conn.prepare(&sql).map_err(es)?;
        let names = stmt.query_map([], |r| r.get::<_, String>(0)).map_err(es)?;
        names.collect::<std::result::Result<_, _>>().map_err(es)
    }

    fn columns(&mut self, db: &str, table: &str) -> Result<Vec<Column>> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, type, pk FROM pragma_table_info(?1, ?2) ORDER BY cid")
            .map_err(es)?;
        let cols = stmt
            .query_map([table, db], |r| {
                Ok(Column {
                    name: r.get(0)?,
                    data_type: r.get(1)?,
                    primary_key: r.get::<_, i64>(2)? > 0,
                })
            })
            .map_err(es)?;
        cols.collect::<std::result::Result<_, _>>().map_err(es)
    }

    fn use_db(&mut self, _db: &str) -> Result<()> {
        // Every statement names its schema; "main" is the default for a bare query.
        Ok(())
    }

    fn execute(&mut self, sql: &str, max_rows: usize) -> Result<Outcome> {
        let mut stmt = self.conn.prepare(sql).map_err(es)?;
        if stmt.column_count() == 0 {
            // `execute` answers with the last write's count, so after a CREATE or a DROP it repeats an old one.
            let before = self.conn.total_changes();
            let n = stmt.execute([]).map_err(es)? as u64;
            let changed = self.conn.total_changes() != before;
            return Ok(Outcome::Affected(if changed { n } else { 0 }));
        }
        let columns: Vec<String> = stmt.column_names().map(String::from).collect();
        let n = columns.len();
        let mut rows = Vec::new();
        let mut repr = Vec::new();
        let mut truncated = false;
        let mut binary = vec![false; n];
        let mut bytes = 0;
        let readonly = stmt.readonly();
        let mut q = stmt.query([]).map_err(es)?;
        while let Some(r) = q.next().map_err(es)? {
            if truncated {
                continue;
            }
            if rows.len() == max_rows {
                truncated = true;
                if readonly {
                    break;
                }
                // A write can produce RETURNING rows before its commit has succeeded.
                continue;
            }
            let row = (0..n).map(|i| cell(r.get_ref_unwrap(i)));
            let (row, storage): (Vec<_>, Vec<_>) = row.unzip();
            bytes += super::result_row_bytes(&row);
            if bytes > super::MAX_BYTES {
                truncated = true;
                if readonly {
                    break;
                }
                continue;
            }
            for (flag, value) in binary.iter_mut().zip(&storage) {
                *flag |= matches!(value, CellRepr::Blob | CellRepr::InvalidText);
            }
            rows.push(row);
            repr.push(storage);
        }
        Ok(Outcome::Rows(RowSet {
            columns,
            rows,
            truncated,
            binary,
            repr,
        }))
    }

    fn execute_bound(&mut self, sql: &str, params: &[Cell]) -> Result<u64> {
        let n = self.conn.execute(sql, params_from_iter(params.iter())).map_err(es)?;
        Ok(n as u64)
    }

    fn execute_edit(&mut self, stmt: &Stmt) -> Result<u64> {
        if stmt.real_params.is_empty() {
            return self.execute_bound(&stmt.sql, &stmt.params);
        }
        use rusqlite::types::Value;
        let params = stmt
            .params
            .iter()
            .enumerate()
            .map(|(i, value)| match value {
                Some(value) if stmt.real_params.binary_search(&i).is_ok() => {
                    value.parse::<f64>().map(Value::Real).map_err(|e| e.to_string())
                }
                Some(value) => Ok(Value::Text(value.clone())),
                None => Ok(Value::Null),
            })
            .collect::<Result<Vec<_>>>()?;
        self.conn
            .execute(&stmt.sql, params_from_iter(params))
            .map(|n| n as u64)
            .map_err(es)
    }

    fn in_transaction(&mut self) -> bool {
        !self.conn.is_autocommit()
    }

    fn default_schema(&self) -> Option<&'static str> {
        Some("main")
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        let handle = self.conn.get_interrupt_handle();
        Box::new(move || handle.interrupt())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use crate::db::Stmt;
    use crate::db::edits::{RowEdit, TableRef, build};

    fn open() -> Box<dyn Driver> {
        let mut d = connect(":memory:").unwrap();
        d.execute("CREATE TABLE person (id INTEGER PRIMARY KEY, name TEXT, note TEXT)", 10)
            .unwrap();
        d.execute("INSERT INTO person VALUES (1, 'Ana', NULL), (2, 'Bo', '')", 10)
            .unwrap();
        d
    }

    fn rows(d: &mut dyn Driver, sql: &str) -> Vec<Vec<Cell>> {
        match d.execute(sql, 100).unwrap() {
            Outcome::Rows(r) => r.rows,
            Outcome::Affected(_) => panic!("expected rows"),
        }
    }

    #[test]
    fn lists_schema() {
        let mut d = open();
        d.execute("CREATE TABLE sqliteX (id INTEGER PRIMARY KEY AUTOINCREMENT)", 1)
            .unwrap();
        assert_eq!(d.databases().unwrap(), ["main"]);
        assert_eq!(d.tables("main").unwrap(), ["person", "sqliteX"]);
        let cols = d.columns("main", "person").unwrap();
        assert_eq!(
            cols.iter().map(|c| c.primary_key).collect::<Vec<_>>(),
            [true, false, false]
        );
    }

    #[test]
    fn null_and_empty_stay_apart_and_rows_are_capped() {
        let mut d = open();
        let Outcome::Rows(r) = d.execute("SELECT note FROM person", 1).unwrap() else {
            panic!()
        };
        assert!(r.truncated);
        assert_eq!(r.rows, [[None]]);
        assert_eq!(rows(&mut *d, "SELECT note FROM person")[1], [Some(String::new())]);
    }

    #[test]
    fn a_truncated_returning_result_still_checks_the_commit() {
        let mut d = open();
        d.execute("PRAGMA foreign_keys = ON", 1).unwrap();
        d.execute(
            "CREATE TABLE child (id INTEGER REFERENCES person(id) DEFERRABLE INITIALLY DEFERRED)",
            1,
        )
        .unwrap();
        let error = d
            .execute("INSERT INTO child VALUES (1), (99) RETURNING id", 1)
            .err()
            .unwrap();
        assert!(error.contains("FOREIGN KEY"), "{error}");
        assert!(rows(&mut *d, "SELECT id FROM child").is_empty());

        let Outcome::Rows(result) = d.execute("INSERT INTO child VALUES (1), (2) RETURNING id", 1).unwrap() else {
            panic!("expected rows")
        };
        assert!(result.truncated);
        assert_eq!(result.rows, [[Some("1".into())]]);
        assert_eq!(
            rows(&mut *d, "SELECT id FROM child ORDER BY id"),
            [[Some("1".into())], [Some("2".into())]]
        );
    }

    #[test]
    fn large_values_stop_the_read_before_the_row_limit() {
        let mut d = open();
        // 12 rows of 5 MB of bytes, 10 MB each as hex text.
        let sql = "WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 12) \
                   SELECT zeroblob(5000000) FROM c";
        let Outcome::Rows(r) = d.execute(sql, 100).unwrap() else {
            panic!()
        };
        assert_eq!((r.rows.len(), r.truncated), (9, true));
    }

    #[test]
    fn wide_null_rows_count_toward_the_memory_limit() {
        let count = 1024;
        let sql = format!(
            "WITH RECURSIVE n(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM n WHERE i < 5000) SELECT {} FROM n",
            vec!["NULL"; count].join(", ")
        );
        let Outcome::Rows(r) = open().execute(&sql, super::super::MAX_ROWS).unwrap() else {
            panic!()
        };
        let bytes = super::super::result_row_bytes(&vec![None; count]);
        assert!(r.truncated);
        assert_eq!(r.rows.len(), super::super::MAX_BYTES / bytes);
    }

    #[test]
    fn a_missing_file_is_an_error_and_is_not_created() {
        let p = std::env::temp_dir().join(format!("fastdb-missing-{}.db", std::process::id()));
        assert!(connect(p.to_str().unwrap()).is_err());
        assert!(!p.exists());
    }

    #[test]
    fn a_failed_commit_rolls_back_and_the_next_apply_works() {
        let p = std::env::temp_dir().join(format!("fastdb-busy-{}.db", std::process::id()));
        std::fs::File::create(&p).unwrap();
        let mut a = connect(p.to_str().unwrap()).unwrap();
        a.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v)", 1).unwrap();
        a.execute("INSERT INTO t VALUES (1, 'x')", 1).unwrap();
        let mut b = connect(p.to_str().unwrap()).unwrap();
        b.execute("BEGIN", 1).unwrap();
        b.execute("SELECT * FROM t", 10).unwrap();
        let st = [Stmt {
            sql: "UPDATE t SET v = ? WHERE id = ?".into(),
            params: vec![Some("y".into()), Some("1".into())],
            real_params: vec![],
            one_row: true,
        }];
        let go = AtomicBool::new(false);
        assert!(a.apply(&st, &go, ("main", "t")).unwrap_err().contains("locked"));
        assert!(!a.in_transaction());
        b.execute("COMMIT", 1).unwrap();
        assert_eq!(a.apply(&st, &go, ("main", "t")), Ok(1));
        a.execute("BEGIN", 1).unwrap();
        assert_eq!(
            a.apply(&st, &go, ("main", "t")),
            Err(crate::db::IN_TRANSACTION.to_string())
        );
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn only_a_write_reports_affected_rows_and_binary_columns_are_marked() {
        let mut d = open();
        let affected = |d: &mut dyn Driver, sql: &str| match d.execute(sql, 10).unwrap() {
            Outcome::Affected(n) => n,
            Outcome::Rows(_) => panic!("expected a count"),
        };
        assert_eq!(affected(&mut *d, "UPDATE person SET note = 'x'"), 2);
        assert_eq!(affected(&mut *d, "CREATE TABLE b (v TEXT)"), 0);
        d.execute("INSERT INTO b VALUES (x'00ff')", 1).unwrap();
        let Outcome::Rows(r) = d.execute("SELECT 'a', v FROM b", 10).unwrap() else {
            panic!()
        };
        assert_eq!(r.binary, [false, true]);
    }

    #[test]
    fn bad_sql_is_an_error_not_a_panic() {
        assert!(open().execute("SELEC 1", 10).is_err());
    }

    #[test]
    fn edits_apply_in_one_transaction_and_roll_back() {
        let mut d = open();
        let t = TableRef {
            db: "main".into(),
            table: "person".into(),
            columns: vec!["id".into(), "name".into(), "note".into()],
            pk: vec![0],
            original_columns: vec![0, 1, 2],
            locked: vec![],
            key_hidden: false,
            no_transaction: false,
            untyped_key: false,
            unsafe_key: false,
        };
        let edits = [
            RowEdit::Update {
                orig: vec![Some("1".into()), Some("Ana".into()), None],
                repr: vec![CellRepr::Integer, CellRepr::Text, CellRepr::Text],
                changes: vec![(1, Some("Anna".into())), (2, None)],
            },
            RowEdit::Delete {
                orig: vec![Some("2".into()), Some("Bo".into()), Some(String::new())],
                repr: vec![CellRepr::Integer, CellRepr::Text, CellRepr::Text],
            },
            RowEdit::Insert(vec![(0, Some("3".into())), (1, Some("Cy".into()))]),
        ];
        let stmts = build(Kind::Sqlite, &t, &edits).unwrap();
        assert_eq!(
            d.apply(&stmts, &AtomicBool::new(true), ("main", "person")),
            Err(String::new()),
            "Stop"
        );
        assert_eq!(rows(&mut *d, "SELECT x'00ff'"), [[Some("0x00FF".into())]]);
        assert_eq!(d.apply(&stmts, &AtomicBool::new(false), ("main", "person")).unwrap(), 3);
        assert_eq!(
            rows(&mut *d, "SELECT id, name, note FROM person ORDER BY id"),
            [
                [Some("1".into()), Some("Anna".into()), None],
                [Some("3".into()), Some("Cy".into()), None]
            ]
        );
        // The second statement fails (duplicate key), so the first must not stay.
        let bad = [
            Stmt {
                sql: "UPDATE person SET name = ? WHERE id = ?".into(),
                params: vec![Some("X".into()), Some("1".into())],
                real_params: vec![],
                one_row: true,
            },
            Stmt {
                sql: "INSERT INTO person (id) VALUES (?)".into(),
                params: vec![Some("1".into())],
                real_params: vec![],
                one_row: true,
            },
        ];
        assert!(d.apply(&bad, &AtomicBool::new(false), ("main", "person")).is_err());
        assert_eq!(
            rows(&mut *d, "SELECT name FROM person WHERE id = 1"),
            [[Some("Anna".into())]]
        );
    }

    #[test]
    fn an_edit_whose_row_is_gone_is_refused_and_nothing_is_kept() {
        let mut d = open();
        let gone = [
            Stmt {
                sql: "UPDATE person SET name = ? WHERE id = ?".into(),
                params: vec![Some("X".into()), Some("1".into())],
                real_params: vec![],
                one_row: true,
            },
            // Someone else deleted row 99, so this matches nothing: it must not pass as "applied".
            Stmt {
                sql: "DELETE FROM person WHERE id = ?".into(),
                params: vec![Some("99".into())],
                real_params: vec![],
                one_row: true,
            },
        ];
        assert_eq!(
            d.apply(&gone, &AtomicBool::new(false), ("main", "person")),
            Err(crate::db::NOT_FOUND.to_string())
        );
        assert_eq!(
            rows(&mut *d, "SELECT name FROM person WHERE id = 1"),
            [[Some("Ana".into())]]
        );
    }
}

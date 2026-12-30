//! Turns the edits made in a result grid into statements. Values are always bound (`?`), never pasted into the SQL;
//! `preview` pastes them only so the person can read what will run.
use super::{Cell, CellRepr, Kind, Stmt};

/// The table a browse tab shows. `pk` holds the indexes (into `columns`) of its primary key.
#[derive(Clone, Debug)]
pub struct TableRef {
    pub db: String,
    pub table: String,
    pub columns: Vec<String>,
    pub pk: Vec<usize>,
    /// Result columns that came directly from the table.
    pub original_columns: Vec<usize>,
    /// Columns that cannot be edited here: a binary value is shown as text (or as "<12 bytes>"), so writing it back
    /// would replace the data with that text.
    pub locked: Vec<bool>,
    /// The table has a primary key but the query does not select all of it, so rows cannot be told apart.
    pub key_hidden: bool,
    /// The engine ignores transactions (MyISAM, Aria), so a failed Apply would keep what already ran: read-only.
    pub no_transaction: bool,
    /// A SQLite key with no type can hold both `1` and `'1'`, which look the same in the grid: read-only.
    pub untyped_key: bool,
    /// A returned key is NULL or its display value cannot identify the original row.
    pub unsafe_key: bool,
}

impl TableRef {
    pub fn is_locked(&self, column: usize) -> bool {
        self.locked.get(column).copied().unwrap_or(false)
    }
}

pub enum RowEdit {
    /// `orig` is the row as it was read; `changes` are (column index, new value).
    Update {
        orig: Vec<Cell>,
        repr: Vec<CellRepr>,
        changes: Vec<(usize, Cell)>,
    },
    /// Only the columns the person filled in, as (column index, value): the others keep the table's default.
    Insert(Vec<(usize, Cell)>),
    Delete {
        orig: Vec<Cell>,
        repr: Vec<CellRepr>,
    },
}

pub fn build(kind: Kind, t: &TableRef, edits: &[RowEdit]) -> Result<Vec<Stmt>, String> {
    if t.pk.is_empty() {
        return Err("This table has no primary key, so a row cannot be told apart. Run an UPDATE instead.".into());
    }
    let table = format!("{}.{}", kind.quote(&t.db), kind.quote(&t.table));
    let col = |i: usize| kind.quote(&t.columns[i]);
    let predicate = |orig: &[Cell], repr: &[CellRepr]| {
        let mut terms = Vec::new();
        let mut params = Vec::new();
        let mut real_params = Vec::new();
        for &i in &t.pk {
            if kind == Kind::Sqlite && matches!(repr.get(i), Some(CellRepr::Real)) {
                real_params.push(params.len());
            }
            terms.push(format!("{} = ?", col(i)));
            params.push(orig[i].clone());
        }
        for &i in &t.original_columns {
            let name = col(i);
            let Some(value) = &orig[i] else {
                terms.push(format!("{name} IS NULL"));
                continue;
            };
            let repr = repr.get(i).copied().unwrap_or_default();
            let (term, value) = original_value(kind, &name, repr, value);
            terms.push(term);
            if matches!(repr, CellRepr::Real) {
                real_params.push(params.len());
            }
            params.push(Some(value.to_owned()));
        }
        (terms.join(" AND "), params, real_params)
    };
    Ok(edits
        .iter()
        .filter_map(|e| match e {
            RowEdit::Update { orig, repr, changes } if !changes.is_empty() => {
                let set = changes
                    .iter()
                    .map(|(i, _)| format!("{} = ?", col(*i)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let (wh, mut keys, mut real_params) = predicate(orig, repr);
                for i in &mut real_params {
                    *i += changes.len();
                }
                let mut params: Vec<Cell> = changes.iter().map(|(_, v)| v.clone()).collect();
                params.append(&mut keys);
                Some(Stmt {
                    sql: format!("UPDATE {table} SET {set} WHERE {wh}"),
                    params,
                    real_params,
                    one_row: true,
                })
            }
            RowEdit::Update { .. } => None,
            RowEdit::Insert(values) => {
                // A column the person left alone is not listed, so a default (an auto key, CURRENT_TIMESTAMP) still
                // applies; naming it with NULL would break a NOT NULL column.
                let sql = if values.is_empty() {
                    match kind {
                        Kind::Sqlite => format!("INSERT INTO {table} DEFAULT VALUES"),
                        _ => format!("INSERT INTO {table} () VALUES ()"),
                    }
                } else {
                    let names = values.iter().map(|(i, _)| col(*i)).collect::<Vec<_>>().join(", ");
                    let marks = vec!["?"; values.len()].join(", ");
                    format!("INSERT INTO {table} ({names}) VALUES ({marks})")
                };
                Some(Stmt {
                    sql,
                    params: values.iter().map(|(_, v)| v.clone()).collect(),
                    real_params: vec![],
                    one_row: true,
                })
            }
            RowEdit::Delete { orig, repr } => {
                let (wh, params, real_params) = predicate(orig, repr);
                Some(Stmt {
                    sql: format!("DELETE FROM {table} WHERE {wh}"),
                    params,
                    real_params,
                    one_row: true,
                })
            }
        })
        .collect())
}

fn original_value<'a>(kind: Kind, col: &str, repr: CellRepr, value: &'a str) -> (String, &'a str) {
    if kind != Kind::Sqlite {
        return if matches!(repr, CellRepr::ServerBytes) {
            (format!("HEX({col}) = ?"), &value[2..])
        } else {
            (
                format!("CAST(CONVERT({col} USING utf8mb4) AS BINARY) = CAST(? AS BINARY)"),
                value,
            )
        };
    }
    let (storage, test, value) = match repr {
        CellRepr::Integer => ("integer", format!("{col} = CAST(? AS INTEGER)"), value),
        CellRepr::Real => ("real", format!("{col} = ?"), value),
        CellRepr::Blob => ("blob", format!("hex({col}) = ?"), &value[2..]),
        CellRepr::InvalidText => ("text", format!("hex({col}) = ?"), &value[2..]),
        _ => ("text", format!("{col} COLLATE BINARY = ?"), value),
    };
    (format!("typeof({col}) = '{storage}' AND {test}"), value)
}

/// The statement with its values written in, for the Apply dialog. Never executed.
pub fn preview(kind: Kind, s: &Stmt) -> String {
    let quote = if kind == Kind::Sqlite { '"' } else { '`' };
    let mut params = s.params.iter();
    let mut out = String::with_capacity(s.sql.len());
    // A `?` inside a quoted name is part of the name. A doubled quote flips this twice, which is right.
    let mut in_name = false;
    for ch in s.sql.chars() {
        in_name ^= ch == quote;
        match (ch, if ch == '?' && !in_name { params.next() } else { None }) {
            ('?', Some(v)) => {
                let value = v.as_deref();
                let sample = value.map(|s| &s[..s.floor_char_boundary(256)]);
                out.push_str(&literal(kind, sample));
                if sample != value {
                    out.push('…');
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn literal(kind: Kind, v: Option<&str>) -> String {
    match v {
        None => "NULL".into(),
        Some(s) if s.parse::<i64>().is_ok_and(|n| n.to_string() == *s) => s.to_owned(),
        Some(s) if kind.backslash_escapes() => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        Some(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(pk: Vec<usize>) -> TableRef {
        TableRef {
            db: "main".into(),
            table: "t".into(),
            columns: vec!["id".into(), "a b".into()],
            pk,
            original_columns: vec![0, 1],
            locked: vec![],
            key_hidden: false,
            no_transaction: false,
            untyped_key: false,
            unsafe_key: false,
        }
    }

    #[test]
    fn builds_bound_statements_and_quotes_names() {
        let e = [RowEdit::Update {
            orig: vec![Some("7".into()), Some("x".into())],
            repr: vec![CellRepr::Integer, CellRepr::Text],
            changes: vec![(1, None)],
        }];
        let s = build(Kind::Sqlite, &t(vec![0]), &e).unwrap();
        assert_eq!(
            s[0].params,
            [None, Some("7".into()), Some("7".into()), Some("x".into())]
        );
        assert_eq!(
            preview(Kind::Sqlite, &s[0]),
            "UPDATE \"main\".\"t\" SET \"a b\" = NULL WHERE \"id\" = 7 AND typeof(\"id\") = 'integer' AND \"id\" = CAST(7 AS INTEGER) AND typeof(\"a b\") = 'text' AND \"a b\" COLLATE BINARY = 'x'"
        );
    }

    #[test]
    fn no_primary_key_is_refused_and_untouched_rows_are_skipped() {
        assert!(build(Kind::Sqlite, &t(vec![]), &[]).is_err());
        let noop = [RowEdit::Update {
            orig: vec![],
            repr: vec![],
            changes: vec![],
        }];
        assert!(build(Kind::Sqlite, &t(vec![0]), &noop).unwrap().is_empty());
    }

    #[test]
    fn preview_escapes_quotes() {
        let s = Stmt {
            sql: "SELECT ?".into(),
            params: vec![Some("it's".into())],
            real_params: vec![],
            one_row: false,
        };
        assert_eq!(preview(Kind::Sqlite, &s), "SELECT 'it''s'");
    }

    #[test]
    fn preview_limits_large_values_without_splitting_utf8() {
        let s = Stmt {
            sql: "SELECT ?".into(),
            params: vec![Some("€".repeat(500))],
            one_row: false,
            real_params: vec![],
        };
        let shown = preview(Kind::Sqlite, &s);
        assert!(shown.ends_with("'…"));
        assert_eq!(shown.matches('€').count(), 85);
        assert_eq!(s.params[0].as_ref().unwrap().chars().count(), 500);
    }

    #[test]
    fn preview_leaves_names_alone_and_doubles_mysql_backslashes() {
        let s = Stmt {
            sql: "UPDATE t SET `a``?` = ?".into(),
            params: vec![Some(r"x\".into())],
            real_params: vec![],
            one_row: true,
        };
        assert_eq!(preview(Kind::MariaDb, &s), r"UPDATE t SET `a``?` = 'x\\'");
    }

    #[test]
    fn an_added_row_lists_only_the_columns_that_were_filled_in() {
        let e = [RowEdit::Insert(vec![(1, Some("x".into()))]), RowEdit::Insert(vec![])];
        let s = build(Kind::MariaDb, &t(vec![0]), &e).unwrap();
        assert_eq!(s[0].sql, "INSERT INTO `main`.`t` (`a b`) VALUES (?)");
        assert_eq!(s[0].params, [Some("x".into())]);
        assert_eq!(s[1].sql, "INSERT INTO `main`.`t` () VALUES ()");
        let s = build(Kind::Sqlite, &t(vec![0]), &e).unwrap();
        assert_eq!(s[1].sql, "INSERT INTO \"main\".\"t\" DEFAULT VALUES");
    }
}

//! The database layer. `Driver` is the extension point: a new engine (PostgreSQL, SQL Server...) is one file that
//! implements it plus one `Kind` variant and one arm in `connect`. Everything above this module (the UI, the edit
//! builder, the CSV export) only sees the trait.
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

pub mod edits;
pub mod mysql;
pub mod sqlite;

/// Errors are the server's own message, ready to show.
pub type Result<T> = std::result::Result<T, String>;

/// One value: `None` is NULL, which is not the same as an empty string.
pub type Cell = Option<String>;

/// Storage information lost when a database value is rendered as text.
#[derive(Clone, Copy, Default)]
pub enum CellRepr {
    #[default]
    Text,
    Integer,
    Real,
    Blob,
    InvalidText,
    ServerBytes,
}

/// A query stops here; browsing a table stops at `BROWSE_ROWS`.
// shortcut: no paging, the rest of a big result is cut and flagged `truncated`; add LIMIT/OFFSET paging when needed.
pub const MAX_ROWS: usize = 10_000;
pub const BROWSE_ROWS: usize = 1_000;
/// And no more rows are read once their text holds this many bytes: 10 000 rows of large values would fill memory.
pub const MAX_BYTES: usize = 100_000_000;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Sqlite,
    MySql,
    MariaDb,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::MariaDb, Kind::MySql, Kind::Sqlite];

    /// An identifier in this engine's quotes. Here and not on `Driver`: the UI thread builds statements and previews
    /// without owning a session.
    pub fn quote(self, name: &str) -> String {
        quote_with(name, if self == Kind::Sqlite { '"' } else { '`' })
    }

    /// MySQL treats `\'` as an escaped quote inside a string; SQLite does not. The statement splitter needs to know.
    pub fn backslash_escapes(self) -> bool {
        self != Kind::Sqlite
    }

    pub fn browse_sql(self, db: &str, table: &str, limit: usize) -> String {
        format!("SELECT * FROM {}.{} LIMIT {limit}", self.quote(db), self.quote(table))
    }

    /// 0 for a file-based engine.
    pub fn default_port(self) -> u16 {
        match self {
            Kind::Sqlite => 0,
            Kind::MySql | Kind::MariaDb => 3306,
        }
    }
}

/// What is saved about a connection. The password is not here: it lives in the keyring.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(default)]
pub struct ConnConfig {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Opened right after connecting (server engines); empty shows them all.
    pub database: String,
    /// The file of a SQLite database.
    pub path: String,
}

pub struct Column {
    pub name: String,
    pub data_type: String,
    pub primary_key: bool,
}

pub struct RowSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// More rows existed than `max_rows`.
    pub truncated: bool,
    /// Per column: some value shown was binary (written out as `0x…`), whatever the column's declared type says.
    pub binary: Vec<bool>,
    pub repr: Vec<Vec<CellRepr>>,
}

pub enum Outcome {
    Rows(RowSet),
    Affected(u64),
}

/// One statement with its bound values (`?` placeholders).
// shortcut: `?` only; PostgreSQL's `$1` needs a placeholder hook on `Driver` when that driver arrives.
#[derive(Clone, PartialEq, Debug)]
pub struct Stmt {
    pub sql: String,
    pub params: Vec<Cell>,
    /// SQLite REAL parameters must be sent as doubles to preserve the read value exactly.
    pub real_params: Vec<usize>,
    /// An edit of one row must change exactly one: a row that is gone (changed by someone else, or a key that does
    /// not match what was read) must not pass silently as "0 rows changed, applied".
    pub one_row: bool,
}

/// What `apply` returns when a statement with `one_row` changed another number of rows (nothing was kept). The
/// window turns it into a translated message.
pub const NOT_FOUND: &str = "row-not-found";

/// What `apply` returns when the person has a transaction of their own open: MySQL's `BEGIN` would commit it.
pub const IN_TRANSACTION: &str = "in-transaction";

/// The answer to a job whose connection dropped with a transaction open: it was rolled back by the server.
pub const LOST: &str = "connection-lost";
pub const STALE_RESULT: &str = "stale-result";
pub const EDIT_TARGET_CHANGED: &str = "edit-target-changed";
pub const APPLY_UNKNOWN: &str = "apply-unknown";
pub const APPLY_PARTIAL_ROLLBACK: &str = "apply-partial-rollback";

/// One live session. A query tab owns one, so a slow query never blocks another tab, and `USE` and transactions
/// stay inside the tab.
pub trait Driver: Send {
    fn databases(&mut self) -> Result<Vec<String>>;
    fn tables(&mut self, db: &str) -> Result<Vec<String>>;
    fn columns(&mut self, db: &str, table: &str) -> Result<Vec<Column>>;
    fn use_db(&mut self, db: &str) -> Result<()>;
    /// One statement. The caller splits scripts (`sql::split`) so Stop works between statements and an error names
    /// the statement that failed.
    fn execute(&mut self, sql: &str, max_rows: usize) -> Result<Outcome>;
    /// A statement with bound values; returns the rows it changed.
    fn execute_bound(&mut self, sql: &str, params: &[Cell]) -> Result<u64>;
    fn execute_edit(&mut self, stmt: &Stmt) -> Result<u64> {
        self.execute_bound(&stmt.sql, &stmt.params)
    }
    /// Interrupts whatever this session is running. It is called from another thread.
    fn canceller(&self) -> Box<dyn Fn() + Send + Sync>;
    /// Whether the connection is still alive (a server closes an idle one). The session reconnects when it is not.
    fn ping(&mut self) -> bool {
        true
    }
    /// Whether a transaction is open, which a reconnect or a `BEGIN` would end.
    fn in_transaction(&mut self) -> bool;
    /// The database the session is in now (after a `USE`); `None` for engines without one.
    fn current_db(&mut self) -> Option<String> {
        None
    }
    /// The schema an unqualified table name means, when that is not the one the tab picked.
    fn default_schema(&self) -> Option<&'static str> {
        None
    }
    /// Whether a rollback undoes writes to this table, which `apply` depends on.
    fn transactional(&mut self, _db: &str, _table: &str) -> bool {
        true
    }
    /// Called inside the edit transaction, before any writes.
    fn check_edit_target(&mut self, db: &str, table: &str) -> Result<()> {
        self.transactional(db, table)
            .then_some(())
            .ok_or_else(|| EDIT_TARGET_CHANGED.into())
    }
    fn commit_edits(&mut self) -> Result<()> {
        self.execute_bound("COMMIT", &[]).map(|_| ())
    }
    fn rollback_edits(&mut self) -> Result<()> {
        self.execute_bound("ROLLBACK", &[])
            .map(|_| ())
            .map_err(|_| APPLY_UNKNOWN.into())
    }
    /// All or nothing. `stop` is Stop: it is checked between statements, where interrupting the server does nothing,
    /// and ends in `Err("")` like a stopped run.
    fn apply(&mut self, stmts: &[Stmt], stop: &AtomicBool, target: (&str, &str)) -> Result<u64> {
        let stopped = || stop.load(Ordering::SeqCst);
        if stopped() {
            return Err(String::new());
        }
        if self.in_transaction() {
            return Err(IN_TRANSACTION.into());
        }
        self.execute_bound("BEGIN", &[])?;
        let mut changed = 0;
        let mut run = || -> Result<()> {
            self.check_edit_target(target.0, target.1)?;
            for s in stmts {
                if stopped() {
                    return Err(String::new());
                }
                match self.execute_edit(s)? {
                    n if s.one_row && n != 1 => return Err(NOT_FOUND.to_string()),
                    n => changed += n,
                }
            }
            if stopped() {
                return Err(String::new());
            }
            Ok(())
        };
        if let Err(e) = run() {
            self.rollback_edits()?;
            return Err(if stopped() { String::new() } else { e });
        }
        if let Err(e) = self.commit_edits() {
            // A server error may leave the transaction open. If rollback cannot be confirmed, the
            // original commit might already have succeeded and repeating the batch is unsafe.
            if e != APPLY_UNKNOWN {
                self.rollback_edits()?;
            }
            return Err(e);
        }
        Ok(changed)
    }
}

fn result_row_bytes(row: &[Cell]) -> usize {
    2 * size_of::<Vec<Cell>>()
        + row.len() * (size_of::<Cell>() + size_of::<CellRepr>())
        + row.iter().flatten().map(String::len).sum::<usize>()
}

pub fn connect(cfg: &ConnConfig, password: &str) -> Result<Box<dyn Driver>> {
    match cfg.kind {
        Kind::Sqlite => sqlite::connect(&cfg.path),
        Kind::MySql | Kind::MariaDb => mysql::connect(cfg, password),
    }
}

/// Binary data as `0x…` text, so that a copy or an export holds the bytes and not a label.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::from("0x"), |mut s, b| {
        let _ = write!(s, "{b:02X}");
        s
    })
}

/// Quotes an identifier by doubling the quote character: the one rule both families share.
fn quote_with(name: &str, q: char) -> String {
    let doubled = name.replace(q, &format!("{q}{q}"));
    format!("{q}{doubled}{q}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_doubles_the_quote() {
        assert_eq!(Kind::MariaDb.quote("a`b"), "`a``b`");
        assert_eq!(Kind::Sqlite.quote("t"), "\"t\"");
        assert_eq!(Kind::MySql.browse_sql("d", "t", 5), "SELECT * FROM `d`.`t` LIMIT 5");
    }

    #[test]
    fn old_config_files_keep_loading() {
        let c: ConnConfig = toml::from_str("name = \"x\"\nkind = \"mariadb\"").unwrap();
        assert_eq!(c.kind, Kind::MariaDb);
        assert_eq!(c.port, 0);
    }
}

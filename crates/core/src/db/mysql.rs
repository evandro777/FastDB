//! MySQL and MariaDB: one driver, because they speak the same protocol and catalog.
use mysql::consts::CapabilityFlags;
use mysql::prelude::Queryable;
use mysql::{Conn, Opts, OptsBuilder, Value};
use std::io::Read;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::time::Duration;

use super::{Cell, Column, ConnConfig, Driver, Kind, Outcome, Result, RowSet};

fn es(e: mysql::Error) -> String {
    e.to_string()
}

pub struct MySql {
    conn: Conn,
    opts: Opts,
    /// What the last probe found, and whether a statement since may have changed it. Probing clears the server's
    /// warnings, so it is done only then, never after an ordinary statement.
    in_tx: bool,
    tx_stale: bool,
}

/// First words of statements that can open or end a transaction. Many commit implicitly: see "Statements That Cause an
/// Implicit Commit" in the MySQL manual.
const TX_WORDS: &[&str] = &[
    "begin",
    "start",
    "set",
    "xa",
    "savepoint",
    "release",
    "commit",
    "rollback",
    "lock",
    "unlock",
    "call",
    "create",
    "alter",
    "drop",
    "truncate",
    "rename",
    "grant",
    "revoke",
    "analyze",
    "cache",
    "check",
    "load",
    "optimize",
    "repair",
    "flush",
    "reset",
    "install",
    "uninstall",
    "change",
    "stop",
];

/// Whether the transaction state must be probed again after `sql`. What a `/*! … */` comment runs is not read word by
/// word: any such comment counts.
fn may_change_tx(sql: &str) -> bool {
    let word = crate::sql::first_word(sql);
    sql.contains("/*!") || sql.contains("/*M!") || TX_WORDS.iter().any(|w| word.eq_ignore_ascii_case(w))
}

// shortcut: plain TCP, no TLS; fine for localhost and a LAN. Add the `rustls-tls-ring` feature and `SslOpts` before
// pointing it at a server across the internet.
pub fn connect(cfg: &ConnConfig, password: &str) -> Result<Box<dyn Driver>> {
    connect_with_timeout(cfg, password, Duration::from_secs(10))
}

fn connect_with_timeout(cfg: &ConnConfig, password: &str, timeout: Duration) -> Result<Box<dyn Driver>> {
    if cfg.host.trim().is_empty() {
        return Err("Enter the server's host name.".into());
    }
    let opts: Opts = OptsBuilder::new()
        .ip_or_hostname(Some(cfg.host.trim()))
        .tcp_port(if cfg.port == 0 {
            cfg.kind.default_port()
        } else {
            cfg.port
        })
        .user(Some(cfg.user.as_str()))
        // An UPDATE reports the rows it matched, not only the ones it changed: Apply counts on that to know a row
        // was found (an UPDATE that sets what is already there changes 0 rows).
        .additional_capabilities(CapabilityFlags::CLIENT_FOUND_ROWS)
        .pass((!password.is_empty()).then_some(password))
        .db_name((!cfg.database.is_empty()).then_some(cfg.database.as_str()))
        // A server may default to autocommit off. Then a plain UPDATE opens a transaction that nothing here would
        // notice, and Apply's BEGIN would commit it.
        // And it may take `\` as a plain character (NO_BACKSLASH_ESCAPES), while `sql` reads it as an escape: one
        // statement here could be three on the server, with a DELETE nobody was asked about.
        // shortcut: not a `SET sql_mode` typed later in the session, nor ANSI_QUOTES (`"a\"` as a name), which is not
        // removed because that would change what a query returns; read the session's mode if either bites.
        .init(vec![
            "SET autocommit=1, sql_mode = TRIM(BOTH ',' FROM \
             REPLACE(CONCAT(',', @@SESSION.sql_mode, ','), ',NO_BACKSLASH_ESCAPES,', ','))",
        ])
        .tcp_connect_timeout(Some(timeout))
        // The server can accept the socket without sending its greeting or finishing authentication.
        .read_timeout(Some(timeout))
        .write_timeout(Some(timeout))
        // A network that silently drops is noticed after about a minute, instead of the tab waiting on it for good.
        // Not a read timeout, which would also cut long queries.
        .tcp_keepalive_time_ms(Some(30_000))
        .tcp_keepalive_probe_interval_secs(Some(10))
        .tcp_keepalive_probe_count(Some(3))
        .into();
    let conn = Conn::new(opts.clone()).map_err(es)?;
    // SAFETY: conn owns the socket and stays alive for the whole borrow.
    let fd = unsafe { BorrowedFd::borrow_raw(conn.as_raw_fd()) };
    let socket = socket2::SockRef::from(&fd);
    socket.set_read_timeout(None).map_err(|e| e.to_string())?;
    socket.set_write_timeout(None).map_err(|e| e.to_string())?;
    Ok(Box::new(MySql {
        conn,
        opts,
        in_tx: false,
        tx_stale: false,
    }))
}

impl MySql {
    fn note(&mut self, sql: &str) {
        self.tx_stale |= may_change_tx(sql);
    }
}

fn text(v: Value) -> Cell {
    match v {
        Value::NULL => None,
        Value::Bytes(b) => Some(String::from_utf8(b).unwrap_or_else(|e| super::hex(e.as_bytes()))),
        Value::Int(i) => Some(i.to_string()),
        Value::UInt(u) => Some(u.to_string()),
        Value::Float(f) => Some(f.to_string()),
        Value::Double(f) => Some(f.to_string()),
        Value::Date(y, mo, d, h, mi, s, us) => {
            let frac = if us > 0 { format!(".{us:06}") } else { String::new() };
            Some(format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}{frac}"))
        }
        Value::Time(neg, days, h, mi, s, us) => {
            let frac = if us > 0 { format!(".{us:06}") } else { String::new() };
            Some(format!(
                "{}{:02}:{mi:02}:{s:02}{frac}",
                if neg { "-" } else { "" },
                u32::from(h) + days * 24
            ))
        }
    }
}

impl Driver for MySql {
    fn ping(&mut self) -> bool {
        self.conn.ping().is_ok()
    }

    fn databases(&mut self) -> Result<Vec<String>> {
        self.conn.query("SHOW DATABASES").map_err(es)
    }

    fn tables(&mut self, db: &str) -> Result<Vec<String>> {
        self.conn
            .exec(
                "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA = ? ORDER BY TABLE_NAME",
                (db,),
            )
            .map_err(es)
    }

    fn columns(&mut self, db: &str, table: &str) -> Result<Vec<Column>> {
        let rows: Vec<(String, String, String)> = self
            .conn
            .exec(
                "SELECT COLUMN_NAME, COLUMN_TYPE, COLUMN_KEY FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? ORDER BY ORDINAL_POSITION",
                (db, table),
            )
            .map_err(es)?;
        Ok(rows
            .into_iter()
            .map(|(name, data_type, key)| Column {
                name,
                data_type,
                primary_key: key == "PRI",
            })
            .collect())
    }

    fn transactional(&mut self, db: &str, table: &str) -> bool {
        // A temporary table can shadow the permanent table in information_schema.
        let table_name = format!("{}.{}", Kind::MySql.quote(db), Kind::MySql.quote(table));
        let definition: std::result::Result<Option<mysql::Row>, _> =
            self.conn.query_first(format!("SHOW CREATE TABLE {table_name}"));
        if !matches!(definition, Ok(Some(row)) if row.get::<String, _>(1).is_some_and(|sql| sql.starts_with("CREATE TABLE ")))
        {
            return false;
        }
        let answer: std::result::Result<Option<String>, _> = self.conn.exec_first(
            "SELECT e.TRANSACTIONS FROM information_schema.TABLES t \
             JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE \
             WHERE t.TABLE_SCHEMA = ? AND t.TABLE_NAME = ? AND
               (@@lower_case_table_names <> 0 OR (BINARY t.TABLE_SCHEMA = BINARY ? AND BINARY t.TABLE_NAME = BINARY ?))",
            (db, table, db, table),
        );
        matches!(answer, Ok(Some(a)) if a == "YES")
    }

    fn check_edit_target(&mut self, db: &str, table: &str) -> Result<()> {
        let table_name = format!("{}.{}", Kind::MySql.quote(db), Kind::MySql.quote(table));
        // Opening the table inside BEGIN holds its metadata lock until COMMIT or ROLLBACK.
        self.conn
            .query_drop(format!("SELECT 1 FROM {table_name} LIMIT 0"))
            .map_err(|_| super::EDIT_TARGET_CHANGED.to_owned())?;
        self.transactional(db, table)
            .then_some(())
            .ok_or_else(|| super::EDIT_TARGET_CHANGED.into())
    }

    fn commit_edits(&mut self) -> Result<()> {
        self.note("COMMIT");
        self.conn.query_drop("COMMIT").map_err(|e| {
            if e.is_connectivity_error() {
                super::APPLY_UNKNOWN.into()
            } else {
                es(e)
            }
        })
    }

    fn rollback_edits(&mut self) -> Result<()> {
        self.execute_bound("ROLLBACK", &[])
            .map_err(|_| super::APPLY_UNKNOWN.to_owned())?;
        if self.conn.warnings() != 0 {
            let warnings: Vec<(String, u32, String)> = self
                .conn
                .query("SHOW WARNINGS")
                .map_err(|_| super::APPLY_UNKNOWN.to_owned())?;
            // A trigger can write to a nontransactional table even when the edit target supports rollback.
            if warnings.iter().any(|(_, code, _)| matches!(code, 1196 | 1751 | 1752)) {
                return Err(super::APPLY_PARTIAL_ROLLBACK.into());
            }
            if warnings.is_empty() {
                return Err(super::APPLY_UNKNOWN.into());
            }
        }
        Ok(())
    }

    fn use_db(&mut self, db: &str) -> Result<()> {
        self.conn
            .query_drop(format!("USE {}", Kind::MySql.quote(db)))
            .map_err(es)
    }

    fn in_transaction(&mut self) -> bool {
        // Outside a transaction a savepoint is forgotten at once, so releasing it fails. Works on both servers and
        // needs no privilege.
        if std::mem::take(&mut self.tx_stale) {
            // The client does not expose the transaction status flag. Use a fresh identifier for
            // each probe so it cannot replace a savepoint from the user's script.
            let mut id = [0; 16];
            self.in_tx = std::fs::File::open("/dev/urandom")
                .and_then(|mut f| f.read_exact(&mut id))
                .map_or(true, |()| {
                    let name = Kind::MySql.quote(&super::hex(&id));
                    self.conn.query_drop(format!("SAVEPOINT {name}")).is_ok()
                        && self.conn.query_drop(format!("RELEASE SAVEPOINT {name}")).is_ok()
                });
        }
        self.in_tx
    }

    fn current_db(&mut self) -> Option<String> {
        self.conn.query_first::<Option<String>, _>("SELECT DATABASE()").ok()??
    }

    fn execute(&mut self, sql: &str, max_rows: usize) -> Result<Outcome> {
        // Read each result to completion, even after reaching the display cap. A SELECT can call
        // a function that writes, and dropping the iterator would discard later errors.
        self.note(sql);
        let mut res = self.conn.query_iter(sql).map_err(es)?;
        // A CALL can return several sets; the first one is shown, the rest is only checked for errors.
        let Some(set) = res.iter() else {
            return Ok(Outcome::Affected(0));
        };
        let columns: Vec<String> = set
            .columns()
            .as_ref()
            .iter()
            .map(|c| c.name_str().into_owned())
            .collect();
        let mut truncated = false;
        let outcome = if columns.is_empty() {
            let n = set.affected_rows();
            drop(set);
            Outcome::Affected(n)
        } else {
            let mut rows = Vec::new();
            let mut repr = Vec::new();
            let mut binary = vec![false; columns.len()];
            let mut bytes = 0;
            for row in set {
                let values = row.map_err(es)?.unwrap();
                if truncated {
                    continue;
                }
                if rows.len() == max_rows {
                    truncated = true;
                    continue;
                }
                let (row, storage): (Vec<_>, Vec<_>) = values
                    .into_iter()
                    .map(|v| {
                        let bytes = matches!(&v, Value::Bytes(b) if std::str::from_utf8(b).is_err());
                        let repr = if bytes {
                            super::CellRepr::ServerBytes
                        } else {
                            super::CellRepr::Text
                        };
                        (text(v), repr)
                    })
                    .unzip();
                bytes += super::result_row_bytes(&row);
                if bytes > super::MAX_BYTES {
                    truncated = true;
                    continue;
                }
                for (flag, value) in binary.iter_mut().zip(&storage) {
                    *flag |= matches!(value, super::CellRepr::ServerBytes);
                }
                rows.push(row);
                repr.push(storage);
            }
            Outcome::Rows(RowSet {
                columns,
                rows,
                truncated,
                binary,
                repr,
            })
        };
        while let Some(set) = res.iter() {
            for row in set {
                row.map_err(es)?;
            }
        }
        Ok(outcome)
    }

    fn execute_bound(&mut self, sql: &str, params: &[Cell]) -> Result<u64> {
        self.note(sql);
        if params.is_empty() {
            // BEGIN and COMMIT are not reliable through the prepared-statement protocol.
            self.conn.query_drop(sql).map_err(es)?;
        } else {
            let values: Vec<Value> = params
                .iter()
                .map(|c| c.as_ref().map_or(Value::NULL, |s| Value::from(s.as_str())))
                .collect();
            self.conn.exec_drop(sql, values).map_err(es)?;
        }
        Ok(self.conn.affected_rows())
    }

    fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
        let (opts, id) = (self.opts.clone(), self.conn.connection_id());
        // KILL QUERY needs a second connection, because this session is busy.
        Box::new(move || {
            if let Ok(mut other) = Conn::new(opts.clone()) {
                let _ = other.query_drop(format!("KILL QUERY {id}"));
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connected_socket_that_never_sends_a_greeting_times_out() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        socket2::SockRef::from(&listener)
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
            // The driver may send a quit packet on drop. It must still close the connection.
            stream.read_to_end(&mut Vec::new())
        });
        let cfg = ConnConfig {
            kind: Kind::MySql,
            host: "127.0.0.1".into(),
            port,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let result = connect_with_timeout(&cfg, "", Duration::from_millis(150));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
        peer.join().unwrap().unwrap();
    }

    #[test]
    fn statements_that_can_end_a_transaction_are_probed() {
        for sql in [
            "begin",
            "-- x\nGRANT SELECT ON a.* TO b",
            "ANALYZE TABLE t",
            "/*!40101 SET autocommit=0 */",
            "/*M!100100 SET autocommit=0 */",
        ] {
            assert!(may_change_tx(sql), "{sql}");
        }
        for sql in ["SELECT 1", "UPDATE t SET a = 1", "/* plain */ INSERT INTO t VALUES (1)"] {
            assert!(!may_change_tx(sql), "{sql}");
        }
    }
}

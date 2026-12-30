//! The MySQL/MariaDB driver against a real server. It needs one, so it only runs on request:
//!
//! ```bash
//! docker run --rm -d --name fastdb-test -e MARIADB_ROOT_PASSWORD=testpw -p 127.0.0.1:33061:3306 mariadb:lts
//! FASTDB_TEST_MYSQL=127.0.0.1:33061:root:testpw cargo test -p fastdb-core --test mysql_live -- --ignored
//! docker stop fastdb-test
//! ```
//!
//! It creates and drops databases named `fastdb_live_test*`, and briefly changes (then restores) two global settings,
//! so run it with `--test-threads=1` and only against a throwaway server.
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use fastdb_core::db::{self, Cell, ConnConfig, Driver, Kind, NOT_FOUND, Outcome, edits};

fn config() -> (ConnConfig, String) {
    let spec = std::env::var("FASTDB_TEST_MYSQL").expect("set FASTDB_TEST_MYSQL=host:port:user:password");
    let p: Vec<&str> = spec.splitn(4, ':').collect();
    let cfg = ConnConfig {
        id: "live".into(),
        name: "live".into(),
        kind: Kind::MariaDb,
        host: p[0].into(),
        port: p[1].parse().unwrap(),
        user: p[2].into(),
        ..Default::default()
    };
    (cfg, p[3].to_string())
}

fn rows(d: &mut dyn Driver, sql: &str) -> Vec<Vec<Cell>> {
    match d.execute(sql, 100).unwrap() {
        Outcome::Rows(r) => r.rows,
        Outcome::Affected(n) => panic!("expected rows, got {n} affected"),
    }
}

fn s(v: &str) -> Cell {
    Some(v.to_string())
}

#[test]
#[ignore]
fn a_backslash_stays_an_escape_whatever_the_server_default() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    let before = rows(&mut *d, "SELECT @@GLOBAL.sql_mode")[0][0].clone().unwrap();
    // First in the list and last: removing it must not eat a neighbour or leave a stray comma.
    for mode in [
        "NO_BACKSLASH_ESCAPES,STRICT_TRANS_TABLES",
        "STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES",
    ] {
        d.execute(&format!("SET GLOBAL sql_mode = '{mode}'"), 1).unwrap();
        let other = db::connect(&cfg, &pw);
        // Restored before any assert, so a failure does not leave the server changed.
        d.execute(&format!("SET GLOBAL sql_mode = '{before}'"), 1).unwrap();
        let mut other = other.expect("connect");
        assert_eq!(
            rows(&mut *other, "SELECT @@SESSION.sql_mode"),
            [[s("STRICT_TRANS_TABLES")]],
            "{mode}"
        );
        assert_eq!(rows(&mut *other, r"SELECT 'a\'b'"), [[s("a'b")]]);
    }
}

#[test]
#[ignore]
fn transactions_use_and_cut_results() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    assert!(!d.in_transaction());
    assert_eq!(rows(&mut *d, "SELECT SLEEP(11)"), [[s("0")]]);
    // A server that defaults to autocommit off must not leave work waiting for a COMMIT nobody sees.
    d.execute("SET GLOBAL autocommit = 0", 1).unwrap();
    let mut other = db::connect(&cfg, &pw).expect("connect");
    d.execute("SET GLOBAL autocommit = 1", 1).unwrap();
    assert_eq!(rows(&mut *other, "SELECT @@autocommit"), [[s("1")]]);
    // Asking must not clear the warnings of an ordinary statement.
    d.execute("SELECT CAST('1x' AS SIGNED)", 1).unwrap();
    assert!(!d.in_transaction());
    assert_eq!(rows(&mut *d, "SHOW WARNINGS").len(), 1);
    // DDL commits, and the state follows.
    d.execute("BEGIN", 1).unwrap();
    assert!(d.in_transaction());
    d.execute("DROP DATABASE IF EXISTS fastdb_no_such_db", 1).unwrap();
    assert!(!d.in_transaction());
    d.execute("BEGIN", 1).unwrap();
    assert!(d.in_transaction());
    let stmt = [db::Stmt {
        sql: "SELECT 1".into(),
        params: vec![],
        real_params: vec![],
        one_row: false,
    }];
    let go = AtomicBool::new(false);
    assert_eq!(
        d.apply(&stmt, &go, ("fastdb_live_tx", "t")),
        Err(db::IN_TRANSACTION.to_string())
    );
    d.execute("SAVEPOINT fastdb_probe", 1).unwrap();
    assert!(d.in_transaction());
    d.execute("ROLLBACK TO SAVEPOINT fastdb_probe", 1).unwrap();
    d.execute("ROLLBACK", 1).unwrap();
    assert!(!d.in_transaction());
    // What a dump hides in a comment is still seen, and so is the end of a transaction by a statement that is not DDL.
    d.execute("/*!40101 SET autocommit=0 */", 1).unwrap();
    assert!(d.in_transaction());
    d.execute("SET autocommit=1", 1).unwrap();
    assert!(!d.in_transaction());
    d.execute("BEGIN", 1).unwrap();
    assert!(d.in_transaction());
    d.execute("FLUSH STATUS", 1).unwrap();
    assert!(!d.in_transaction());

    // A selected routine is sent whole, `;` and all.
    d.execute("CREATE DATABASE IF NOT EXISTS fastdb_live_routine", 1)
        .unwrap();
    d.use_db("fastdb_live_routine").unwrap();
    d.execute("CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END;", 1)
        .unwrap();
    assert_eq!(rows(&mut *d, "CALL p()"), [[s("1")]]);
    d.execute("DROP DATABASE fastdb_live_routine", 1).unwrap();

    d.execute("USE information_schema", 1).unwrap();
    assert_eq!(d.current_db().as_deref(), Some("information_schema"));

    let many = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 100) SELECT i FROM n";
    let Outcome::Rows(r) = d.execute(many, 5).unwrap() else {
        panic!("expected rows")
    };
    assert!(r.truncated && r.rows.len() == 5);
    assert_eq!(rows(&mut *d, "SELECT 42"), [[s("42")]]);
    // Large values are cut by size, and the session still works.
    let wide = "SELECT REPEAT('x', 10000000) FROM information_schema.COLUMNS LIMIT 20";
    let Outcome::Rows(r) = d.execute(wide, 100).unwrap() else {
        panic!("expected rows")
    };
    assert!(r.truncated && r.rows.len() == 9, "{}", r.rows.len());
    assert_eq!(rows(&mut *d, "SELECT 42"), [[s("42")]]);
}

#[test]
#[ignore]
fn a_server_result_limit_preserves_function_writes_and_reports_later_errors() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).unwrap();
    let schema = "fastdb_live_test_capped";
    d.execute("DROP DATABASE IF EXISTS fastdb_live_test_capped", 1).unwrap();
    d.execute("CREATE DATABASE fastdb_live_test_capped", 1).unwrap();
    d.use_db(schema).unwrap();
    d.execute("CREATE TABLE audit_log (id INT)", 1).unwrap();
    d.execute(
        concat!(
            "CREATE FUNCTION record_id(i INT) RETURNS TEXT DETERMINISTIC MODIFIES SQL DATA ",
            "BEGIN INSERT INTO audit_log VALUES (i); RETURN REPEAT('x', 60000); END"
        ),
        1,
    )
    .unwrap();
    let Outcome::Rows(result) = d
        .execute(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 100) SELECT record_id(i) FROM n",
            1,
        )
        .unwrap()
    else {
        panic!("expected rows")
    };
    assert!(result.truncated);
    assert_eq!(result.rows.len(), 1);
    assert_eq!(rows(&mut *d, "SELECT COUNT(*) FROM audit_log"), [[s("100")]]);

    d.execute(
        concat!(
            "CREATE PROCEDURE fail_late() BEGIN SELECT 1 UNION ALL SELECT 2; ",
            "SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'after the first result'; END"
        ),
        1,
    )
    .unwrap();
    let error = d.execute("CALL fail_late()", 1).err().unwrap();
    assert!(error.contains("after the first result"), "{error}");
    assert_eq!(rows(&mut *d, "SELECT 42"), [[s("42")]]);
    d.execute("DROP DATABASE fastdb_live_test_capped", 1).unwrap();
}

#[test]
#[ignore]
fn a_real_server_end_to_end() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    assert!(d.ping());

    d.execute("DROP DATABASE IF EXISTS fastdb_live_test", 1).unwrap();
    d.execute("CREATE DATABASE fastdb_live_test", 1).unwrap();
    d.use_db("fastdb_live_test").unwrap();
    d.execute(
        "CREATE TABLE person (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(40) NOT NULL, note TEXT, \
         made TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, raw BLOB)",
        1,
    )
    .unwrap();
    d.execute("INSERT INTO person (name, note, raw) VALUES ('Ana', NULL, 'abc'), ('Bo', '', NULL), ('Cy', 'it''s; here', NULL)", 1)
        .unwrap();

    // The catalog: databases, tables, columns and the primary key.
    assert!(d.databases().unwrap().contains(&"fastdb_live_test".to_string()));
    assert_eq!(d.tables("fastdb_live_test").unwrap(), ["person"]);
    let cols = d.columns("fastdb_live_test", "person").unwrap();
    assert_eq!(
        cols.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        ["id", "name", "note", "made", "raw"]
    );
    assert_eq!(
        cols.iter().map(|c| c.primary_key).collect::<Vec<_>>(),
        [true, false, false, false, false]
    );

    // Rows: NULL and an empty string stay apart, a timestamp reads as text, and a script's statements run one by one.
    let all = rows(&mut *d, "SELECT id, name, note, made FROM person ORDER BY id");
    assert_eq!(all[0][2], None);
    assert_eq!(all[1][2], s(""));
    assert_eq!(all[2][2], s("it's; here"));
    assert!(all[0][3].as_deref().unwrap().starts_with("20"), "{:?}", all[0][3]);

    // An UPDATE reports the rows it matched, also when it sets what is already there.
    let Outcome::Affected(n) = d.execute("UPDATE person SET name = 'Ana' WHERE id = 1", 1).unwrap() else {
        panic!()
    };
    assert_eq!(n, 1, "CLIENT_FOUND_ROWS: matched, not changed");
    assert!(d.execute("SELEC 1", 1).is_err());

    // Editing like the grid does: an update, a delete, and an insert that names only the column that was filled in
    // (`made` is NOT NULL with a default, so listing it as NULL would fail).
    let t = edits::TableRef {
        db: "fastdb_live_test".into(),
        table: "person".into(),
        columns: cols.iter().map(|c| c.name.clone()).collect(),
        pk: vec![0],
        original_columns: (0..cols.len()).collect(),
        locked: vec![false, false, false, false, true],
        key_hidden: false,
        no_transaction: false,
        untyped_key: false,
        unsafe_key: false,
    };
    // MyISAM ignores a rollback, so the window keeps such a table read-only.
    d.execute("CREATE TABLE old_style (id INT PRIMARY KEY) ENGINE=MyISAM", 1)
        .unwrap();
    assert!(!d.transactional("fastdb_live_test", "old_style"));
    assert!(d.transactional("fastdb_live_test", "person"));
    d.execute("DROP TABLE old_style", 1).unwrap();
    let db::Outcome::Rows(orig) = d
        .execute("SELECT id, name, note, made, raw FROM person ORDER BY id", 10)
        .unwrap()
    else {
        panic!("expected rows")
    };
    let list = [
        edits::RowEdit::Update {
            orig: orig.rows[0].clone(),
            repr: orig.repr[0].clone(),
            changes: vec![(1, s("Anna")), (2, s("ünïcode ✓"))],
        },
        edits::RowEdit::Delete {
            orig: orig.rows[1].clone(),
            repr: orig.repr[1].clone(),
        },
        edits::RowEdit::Insert(vec![(1, s("Dee"))]),
    ];
    let stmts = edits::build(Kind::MariaDb, &t, &list).unwrap();
    let mut other = db::connect(&cfg, &pw).unwrap();
    other
        .execute("UPDATE fastdb_live_test.person SET name = 'ANA' WHERE id = 1", 1)
        .unwrap();
    assert_eq!(
        d.apply(&stmts, &AtomicBool::new(false), ("fastdb_live_test", "person")),
        Err(NOT_FOUND.into())
    );
    assert_eq!(
        rows(&mut *d, "SELECT id, name FROM person ORDER BY id"),
        [vec![s("1"), s("ANA")], vec![s("2"), s("Bo")], vec![s("3"), s("Cy")]]
    );
    other
        .execute("UPDATE fastdb_live_test.person SET name = 'Ana' WHERE id = 1", 1)
        .unwrap();
    assert_eq!(
        d.apply(&stmts, &AtomicBool::new(false), ("fastdb_live_test", "person"))
            .unwrap(),
        3
    );
    let after = rows(&mut *d, "SELECT id, name, note FROM person ORDER BY id");
    // Row 1 updated (with non-ASCII text), row 2 deleted, row 3 untouched, and the new row 4 took its defaults.
    assert_eq!(after.len(), 3);
    assert_eq!((after[0][1].clone(), after[0][2].clone()), (s("Anna"), s("ünïcode ✓")));
    assert_eq!((after[1][0].clone(), after[1][1].clone()), (s("3"), s("Cy")));
    assert_eq!(
        (after[2][0].clone(), after[2][1].clone(), after[2][2].clone()),
        (s("4"), s("Dee"), None)
    );
    let made = rows(&mut *d, "SELECT made FROM person WHERE id = 4");
    assert!(
        made[0][0].as_deref().unwrap().starts_with("20"),
        "the default timestamp applied"
    );
    d.execute("DROP DATABASE fastdb_live_test", 1).unwrap();
}

#[test]
#[ignore]
fn apply_refuses_a_missing_row_and_keeps_nothing() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    d.execute("DROP DATABASE IF EXISTS fastdb_live_test2", 1).unwrap();
    d.execute("CREATE DATABASE fastdb_live_test2", 1).unwrap();
    d.use_db("fastdb_live_test2").unwrap();
    d.execute("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(10))", 1)
        .unwrap();
    d.execute("INSERT INTO t VALUES (1, 'a')", 1).unwrap();
    let stmts = [
        db::Stmt {
            sql: "UPDATE t SET v = ? WHERE id = ?".into(),
            params: vec![s("x"), s("1")],
            real_params: vec![],
            one_row: true,
        },
        db::Stmt {
            sql: "DELETE FROM t WHERE id = ?".into(),
            params: vec![s("99")],
            real_params: vec![],
            one_row: true,
        },
    ];
    assert_eq!(
        d.apply(&stmts, &AtomicBool::new(false), ("fastdb_live_test2", "t")),
        Err(NOT_FOUND.to_string())
    );
    assert_eq!(
        rows(&mut *d, "SELECT v FROM t"),
        [[s("a")]],
        "the first statement was rolled back"
    );
    d.execute("DROP DATABASE fastdb_live_test2", 1).unwrap();
}

#[test]
#[ignore]
fn apply_pins_the_target_and_refuses_engine_changes_or_temporary_tables() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).unwrap();
    let mut other = db::connect(&cfg, &pw).unwrap();
    let schema = "fastdb_live_test_target";
    d.execute("DROP DATABASE IF EXISTS fastdb_live_test_target", 1).unwrap();
    d.execute("CREATE DATABASE fastdb_live_test_target", 1).unwrap();
    d.use_db(schema).unwrap();
    other.use_db(schema).unwrap();
    d.execute("CREATE TABLE t (id INT PRIMARY KEY) ENGINE=InnoDB", 1)
        .unwrap();
    assert!(d.transactional(schema, "t"));
    other.execute("SET SESSION lock_wait_timeout = 1", 1).unwrap();
    d.execute_bound("BEGIN", &[]).unwrap();
    d.check_edit_target(schema, "t").unwrap();
    assert!(
        other.execute("ALTER TABLE t ENGINE=MyISAM", 1).is_err(),
        "DDL must wait on the open edit transaction"
    );
    d.execute_bound("ROLLBACK", &[]).unwrap();
    other.execute("ALTER TABLE t ENGINE=MyISAM", 1).unwrap();
    let stmts = [db::Stmt {
        sql: "INSERT INTO t VALUES (1)".into(),
        params: vec![],
        real_params: vec![],
        one_row: true,
    }];
    let stop = AtomicBool::new(false);
    assert_eq!(
        d.apply(&stmts, &stop, (schema, "t")),
        Err(db::EDIT_TARGET_CHANGED.into())
    );
    assert!(rows(&mut *other, "SELECT id FROM t").is_empty());
    other.execute("ALTER TABLE t ENGINE=InnoDB", 1).unwrap();
    d.execute("CREATE TEMPORARY TABLE t (id INT PRIMARY KEY) ENGINE=InnoDB", 1)
        .unwrap();
    assert!(!d.transactional(schema, "t"));
    assert_eq!(
        d.apply(&stmts, &stop, (schema, "t")),
        Err(db::EDIT_TARGET_CHANGED.into())
    );
    assert!(rows(&mut *d, "SELECT id FROM t").is_empty());
    d.execute("DROP TEMPORARY TABLE t", 1).unwrap();
    assert_eq!(d.apply(&stmts, &stop, (schema, "t")), Ok(1));
    d.execute("CREATE TABLE audit_log (id INT) ENGINE=MyISAM", 1).unwrap();
    d.execute(
        "CREATE TRIGGER t_audit AFTER INSERT ON t FOR EACH ROW INSERT INTO audit_log VALUES (NEW.id)",
        1,
    )
    .unwrap();
    let mut batch = stmts.to_vec();
    batch.insert(
        0,
        db::Stmt {
            sql: "INSERT INTO t VALUES (2)".into(),
            ..stmts[0].clone()
        },
    );
    assert_eq!(
        d.apply(&batch, &stop, (schema, "t")),
        Err(db::APPLY_PARTIAL_ROLLBACK.into())
    );
    assert_eq!(rows(&mut *other, "SELECT id FROM t"), [[s("1")]]);
    assert_eq!(rows(&mut *other, "SELECT id FROM audit_log"), [[s("2")]]);
    d.execute("DROP DATABASE fastdb_live_test_target", 1).unwrap();
}

/// Format SQL must either refuse a statement or leave what it does alone. CI runs this on every `sqlformat` bump.
#[test]
#[ignore]
fn format_sql_never_changes_what_a_statement_stores() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    d.execute("DROP DATABASE IF EXISTS fastdb_live_format", 1).unwrap();
    d.execute("CREATE DATABASE fastdb_live_format", 1).unwrap();
    d.use_db("fastdb_live_format").unwrap();
    d.execute("CREATE TABLE t (a TEXT, b TEXT)", 1).unwrap();
    let mut stored = |sql: &str| {
        d.execute("DELETE FROM t", 1).unwrap();
        d.execute(sql, 1).unwrap_or_else(|e| panic!("{sql}: {e}"));
        rows(&mut *d, "SELECT a, b FROM t")
    };
    for sql in [
        r"insert into t values ('C:\\', 'x  y(z)')",
        r#"insert into t values ("a\\", 'y  z(w)')"#,
        "insert into t values ('it''s  x', 'first\n    second')",
        "insert into t select 0x41, 'q'",
        "insert into t select group_concat(c order by c separator '  ,  '), count(*) from (select 'x' c) s",
    ] {
        if let Some(formatted) = fastdb_core::sql::format(sql, 4, true) {
            assert_eq!(stored(&formatted), stored(sql), "{formatted}");
        }
    }
    d.execute("DROP DATABASE fastdb_live_format", 1).unwrap();
}

#[test]
#[ignore]
fn stop_kills_a_running_query_and_the_session_survives() {
    let (cfg, pw) = config();
    let mut d = db::connect(&cfg, &pw).expect("connect");
    let cancel = d.canceller();
    let started = Instant::now();
    let job = std::thread::spawn(move || {
        let r = d.execute("SELECT SLEEP(30)", 10);
        (r.is_err() || matches!(r, Ok(Outcome::Rows(_))), d)
    });
    std::thread::sleep(Duration::from_millis(500));
    cancel();
    let (_, mut d) = job.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "KILL QUERY should end SLEEP(30) at once"
    );
    // A killed query leaves the connection usable.
    assert_eq!(rows(&mut *d, "SELECT 1"), [[s("1")]]);
}

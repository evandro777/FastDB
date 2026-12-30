//! Database sessions on their own threads. A query tab owns one session and every connection has one more for its tree,
//! so a slow query never blocks another tab or the tree. A job runs on the session's thread and answers with an `Event`,
//! which comes back to the UI thread through `EVENTS` (the UI never waits on the network).
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use fastdb_core::{
    db::{self, ConnConfig, Driver, RowSet, edits::TableRef},
    sql,
};

use crate::Main;

type CompletionFields = (Option<Vec<String>>, Vec<(String, String)>);

/// What a finished job reports. `tab` and `run` let the UI drop an answer for a tab that closed or a run that was
/// replaced.
// A few events per click, each moved once into the queue: boxing the big one would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Databases {
        conn: String,
        /// The sidebar's `ConnNode::run` that asked.
        run: u64,
        result: Result<Vec<String>, String>,
    },
    Tables {
        conn: String,
        run: u64,
        db: String,
        result: Result<Vec<String>, String>,
    },
    CompletionSchema {
        conn: String,
        db: String,
        generation: u64,
        requested: Vec<String>,
        result: Result<CompletionFields, String>,
    },
    Ran {
        tab: u64,
        run: u64,
        result: Result<RunOutput, RunFailure>,
        /// The tab's session has a transaction open now, whether the run worked or not. The session fills it in.
        in_transaction: bool,
        /// Set when a `USE` moved the session, also when a later statement failed: the tab follows it.
        database: Option<String>,
    },
    Applied {
        tab: u64,
        run: u64,
        result: Result<u64, String>,
    },
    ApplyPrepared {
        generation: u64,
        tab: u64,
        grid: i32,
        result: Result<crate::PreparedApply, String>,
    },
    Tested {
        /// `App::test_run` when Test was pressed: an answer for an older dialog or test is dropped.
        run: u64,
        result: Result<(), String>,
    },
    /// A password could not be saved or removed in the keyring.
    SecretFailed(String),
    /// The CSV file was written (Ok: where, and whether the result had been cut) or could not be.
    Exported {
        tab: u64,
        result: Result<(String, bool), String>,
    },
    /// The SQLite file chosen in the connection dialog.
    PickedFile { request: u64, path: String },
}

pub struct RunOutput {
    /// The last result that had rows.
    pub rows: Option<RowSet>,
    pub row_statement: Option<usize>,
    /// Rows changed by the statements that had none to show.
    pub affected: u64,
    pub statements: usize,
    pub elapsed: Duration,
    /// Set when the tab ran its own browse query: what makes the grid editable.
    pub table: Option<TableRef>,
}

#[derive(Debug, Default, PartialEq)]
pub struct RunFailure {
    pub message: String,
    pub statement: Option<usize>,
}

impl From<String> for RunFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            statement: None,
        }
    }
}

pub static EVENTS: Mutex<VecDeque<Event>> = Mutex::new(VecDeque::new());

pub fn push(weak: &slint::Weak<Main>, event: Event) {
    EVENTS.lock().unwrap_or_else(|e| e.into_inner()).push_back(event);
    let _ = weak.upgrade_in_event_loop(|ui| ui.invoke_thread_event());
}

/// A job gets the live session, or the reason there is none (the connection failed), and answers with an event.
type Job = Box<dyn FnOnce(Result<&mut dyn Driver, &str>) -> Event + Send>;

#[derive(Default)]
struct Cancellation {
    state: Mutex<CancelState>,
    finished: Condvar,
}

#[derive(Default)]
struct CancelState {
    callback: Option<Arc<dyn Fn() + Send + Sync>>,
    active: bool,
    pending: bool,
}

impl Cancellation {
    fn begin(&self) {
        self.state.lock().unwrap().active = true;
    }

    fn end(&self) {
        let mut state = self.state.lock().unwrap();
        state.active = false;
        // A server cancellation addresses the whole session. Its reply must arrive before a new job uses it.
        drop(self.finished.wait_while(state, |s| s.pending).unwrap());
    }

    fn request(self: &Arc<Self>) {
        let mut state = self.state.lock().unwrap();
        if !state.active || state.pending {
            return;
        }
        let Some(cancel) = state.callback.clone() else { return };
        state.pending = true;
        let shared = self.clone();
        std::thread::spawn(move || {
            cancel();
            shared.state.lock().unwrap().pending = false;
            shared.finished.notify_one();
        });
    }
}

#[cfg(test)]
#[test]
fn a_session_waits_for_a_delayed_stop_before_finishing_the_job() {
    let shared = Arc::<Cancellation>::default();
    let (started, first) = mpsc::channel();
    let (release, second) = mpsc::channel();
    let second = Mutex::new(second);
    shared.state.lock().unwrap().callback = Some(Arc::new(move || {
        started.send(()).unwrap();
        second.lock().unwrap().recv().unwrap();
    }));
    shared.begin();
    shared.request();
    first.recv_timeout(Duration::from_secs(1)).unwrap();
    let (finished, done) = mpsc::channel();
    let end = std::thread::spawn(move || {
        shared.end();
        finished.send(()).unwrap();
    });
    let early = done.recv_timeout(Duration::from_millis(50));
    release.send(()).unwrap();
    end.join().unwrap();
    assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout));
    done.recv().unwrap();
}

pub struct Session {
    tx: mpsc::Sender<(Job, bool)>,
    /// Set by Stop: the statements of a script that have not started are skipped.
    pub stop_requested: Arc<AtomicBool>,
    canceller: Arc<Cancellation>,
}

impl Session {
    /// Connects on the new thread, so the window never waits for the network. `password` is one just typed in the
    /// connection dialog: it is used as it is, because the keyring may not have it yet (it is saved on another thread
    /// at the same moment). Without one the password comes from the keyring, on this thread too (a D-Bus call).
    pub fn open(cfg: ConnConfig, weak: slint::Weak<Main>, password: Option<String>) -> Session {
        let (tx, rx) = mpsc::channel::<(Job, bool)>();
        let canceller = Arc::<Cancellation>::default();
        let shared = canceller.clone();
        std::thread::spawn(move || {
            let mut session = connect(&cfg, &weak, password.as_deref());
            set_canceller(&shared, &session);
            // Asked after each job, because a dropped connection can no longer say.
            let mut in_transaction = false;
            // The loop ends when the Session is dropped (its sender closes): closing a tab frees the connection.
            while let Ok((job, allow_reconnect)) = rx.recv() {
                shared.begin();
                let reconnect = || {
                    let fresh = connect(&cfg, &weak, password.as_deref());
                    set_canceller(&shared, &fresh);
                    fresh
                };
                let event = step(&mut session, &mut in_transaction, reconnect, job, allow_reconnect);
                shared.end();
                if matches!(&event, Event::Applied { result: Err(e), .. } if e == db::APPLY_UNKNOWN) {
                    session = Err(db::APPLY_UNKNOWN.into());
                    set_canceller(&shared, &session);
                }
                push(&weak, event);
            }
        });
        Session {
            tx,
            stop_requested: Arc::default(),
            canceller,
        }
    }

    pub fn submit(&self, job: impl FnOnce(Result<&mut dyn Driver, &str>) -> Event + Send + 'static) {
        let _ = self.tx.send((Box::new(job), true));
    }

    pub fn submit_apply(&self, job: impl FnOnce(Result<&mut dyn Driver, &str>) -> Event + Send + 'static) {
        let _ = self.tx.send((Box::new(job), false));
    }

    /// Interrupts the running statement and skips the rest of the script. The interrupt opens a network connection
    /// for MySQL, so it runs on its own thread.
    pub fn stop(&self) {
        self.stop_requested.store(true, Ordering::SeqCst);
        self.canceller.request();
    }
}

type Connected = Result<Box<dyn Driver>, String>;

/// One job on a session: reconnects first when needed, and notes whether a transaction is open afterwards.
fn step(
    session: &mut Connected,
    in_transaction: &mut bool,
    reconnect: impl FnOnce() -> Connected,
    job: Job,
    allow_reconnect: bool,
) -> Event {
    // A server closes an idle connection (MySQL's wait_timeout) and one that failed to connect should get another
    // chance, so every job starts on a live connection.
    let alive = match session {
        Ok(d) => d.ping(),
        Err(_) => false,
    };
    // A silent reconnect would let a COMMIT "succeed" after the server rolled the work back.
    let lost = !alive && std::mem::take(in_transaction);
    if !alive {
        *session = if allow_reconnect {
            reconnect()
        } else {
            Err(db::STALE_RESULT.into())
        };
    }
    let mut event = match session {
        _ if lost => job(Err(db::LOST)),
        Ok(d) => job(Ok(&mut **d)),
        Err(e) => job(Err(e.as_str())),
    };
    if let Ok(d) = session {
        *in_transaction = d.in_transaction();
    }
    if let Event::Ran {
        in_transaction: open, ..
    } = &mut event
    {
        *open = *in_transaction;
    }
    event
}

/// The keyring problem is told once per run, not at every session and reconnect.
static KEYRING_WARNED: AtomicBool = AtomicBool::new(false);

fn set_canceller(shared: &Cancellation, session: &Result<Box<dyn Driver>, String>) {
    shared.state.lock().unwrap().callback = session.as_ref().ok().map(|d| Arc::from(d.canceller()));
}

fn connect(cfg: &ConnConfig, weak: &slint::Weak<Main>, typed: Option<&str>) -> Result<Box<dyn Driver>, String> {
    // A file has no password, so the keyring is not asked (and cannot prompt to unlock for nothing).
    let password = match (cfg.kind, typed) {
        (db::Kind::Sqlite, _) => String::new(),
        (_, Some(p)) => p.to_string(),
        _ => match fastdb_core::secrets::get(&cfg.id) {
            Ok(p) => p.unwrap_or_default(),
            // No keyring is no reason to refuse: a server without a password works, and a wrong one is reported by the
            // server in words the person can read. The keyring problem is shown as well.
            Err(e) => {
                if !KEYRING_WARNED.swap(true, Ordering::SeqCst) {
                    push(weak, Event::SecretFailed(e));
                }
                String::new()
            }
        },
    };
    db::connect(cfg, &password)
}

/// Runs the statements of one tab. `Err` with an empty message means Stop ended it: nothing failed.
pub fn run_script(
    d: &mut dyn Driver,
    database: &str,
    statements: &[String],
    stop: &AtomicBool,
    browse: Option<(String, String)>,
    // Where a `USE` took the session. Not in `RunOutput`: a later statement may fail after it.
    moved: &mut Option<String>,
) -> Result<RunOutput, RunFailure> {
    // The caller clears `stop` before queuing the job: clearing it here would forget a Stop pressed while connecting.
    if stop.load(Ordering::SeqCst) {
        return Err(RunFailure::default());
    }
    let started = std::time::Instant::now();
    if !database.is_empty() {
        d.use_db(database)?;
    }
    let (mut rows, mut affected, mut done) = (None, 0, 0);
    let mut row_statement = None;
    for (i, sql) in statements.iter().enumerate() {
        if stop.load(Ordering::SeqCst) {
            return Err(RunFailure::default());
        }
        match d.execute(sql, db::MAX_ROWS) {
            Ok(db::Outcome::Rows(r)) => {
                rows = Some(r);
                row_statement = Some(i);
            }
            Ok(db::Outcome::Affected(n)) => affected += n,
            // An interrupted statement is the answer to Stop, not an error of the statement.
            Err(_) if stop.load(Ordering::SeqCst) => return Err(RunFailure::default()),
            Err(message) => {
                return Err(RunFailure {
                    message,
                    statement: Some(i),
                });
            }
        }
        if sql::first_word(sql).eq_ignore_ascii_case("use") {
            *moved = d.current_db();
        }
        done += 1;
    }
    // A browse asks for one row more than it shows, which is how it knows there were more.
    if let (Some(_), Some(r)) = (&browse, &mut rows)
        && r.rows.len() > db::BROWSE_ROWS
    {
        r.rows.truncate(db::BROWSE_ROWS);
        r.truncated = true;
    }
    // The grid is editable when the result is the rows of one table: the tab's own browse, or a plain
    // `SELECT … FROM table` typed by hand. Only a column that is really one of the table's is editable, and only with
    // all of its primary key in the result.
    let source = match (browse, statements) {
        (Some((db_name, table)), _) => Some((db_name, table, None)),
        // Only MySQL has no schema of its own for a bare name, and only it reads `"x"` as a string.
        (None, [one]) => sql::single_table(one, d.default_schema().is_none()).and_then(|s| {
            // SQLite reads a bare name from `temp` first: writing to `main` would change a table that was never shown.
            if s.db.is_none()
                && d.default_schema().is_some()
                && !d.columns("temp", &s.table).unwrap_or_default().is_empty()
            {
                return None;
            }
            let db_name =
                s.db.unwrap_or_else(|| d.default_schema().unwrap_or(database).to_string());
            (!db_name.is_empty()).then_some((db_name, s.table, s.columns))
        }),
        _ => None,
    };
    let table = match (&rows, source) {
        (Some(r), Some(source)) => editable_table(d, r, source),
        _ => None,
    };
    Ok(RunOutput {
        rows,
        row_statement,
        affected,
        statements: done,
        elapsed: started.elapsed(),
        table,
    })
}

/// (database, table, one entry per selected item or `None` for `*`).
type Source = (String, String, Option<Vec<Option<String>>>);

fn editable_table(d: &mut dyn Driver, r: &RowSet, (db_name, table, items): Source) -> Option<TableRef> {
    let cols = d.columns(&db_name, &table).unwrap_or_default();
    if cols.is_empty() {
        return None;
    }
    // The item behind each result column; a mismatch means the parse was wrong, so nothing is editable.
    let names: Vec<Option<&str>> = match &items {
        None => r.columns.iter().map(|c| Some(c.as_str())).collect(),
        Some(items) if items.len() == r.columns.len() => items.iter().map(Option::as_deref).collect(),
        Some(_) => return None,
    };
    // The table's own column behind each result column (case-insensitive, like the engines). The second appearance of
    // a column is locked, so a change is never shown in one copy only.
    let mut seen: Vec<&str> = Vec::new();
    let real: Vec<Option<&db::Column>> = names
        .iter()
        .map(|n| {
            let c = cols
                .iter()
                .find(|c| n.is_some_and(|n| c.name.eq_ignore_ascii_case(n)))?;
            if seen.contains(&c.name.as_str()) {
                return None;
            }
            seen.push(&c.name);
            Some(c)
        })
        .collect();
    let table_keys = cols.iter().filter(|c| c.primary_key).count();
    let pk: Vec<usize> = (0..real.len())
        .filter(|&i| real[i].is_some_and(|c| c.primary_key))
        .collect();
    let key_hidden = table_keys > 0 && pk.len() != table_keys;
    let no_transaction = !d.transactional(&db_name, &table);
    // Only SQLite (the one with a default schema) stores values of any type in a key.
    let untyped_key = d.default_schema().is_some() && cols.iter().any(|c| c.primary_key && is_untyped(&c.data_type));
    let unsafe_key = pk.iter().any(|&i| {
        r.binary[i]
            || real[i].is_some_and(|c| is_binary_type(&c.data_type))
            || r.rows.iter().any(|row| row[i].is_none())
    });
    Some(TableRef {
        db: db_name,
        table,
        columns: real
            .iter()
            .zip(&r.columns)
            .map(|(c, label)| c.map_or_else(|| label.clone(), |c| c.name.clone()))
            .collect(),
        pk: if key_hidden || no_transaction || untyped_key || unsafe_key {
            Vec::new()
        } else {
            pk
        },
        original_columns: (0..real.len()).filter(|&i| real[i].is_some()).collect(),
        // A binary column is read-only too: its bytes are shown as text, and writing that text back would replace them.
        locked: real
            .iter()
            .zip(&r.binary)
            .map(|(c, &bytes)| bytes || c.is_none_or(|c| is_binary_type(&c.data_type)))
            .collect(),
        key_hidden,
        no_transaction,
        untyped_key,
        unsafe_key,
    })
}

/// SQLite converts nothing for a column with no declared type, `ANY`, or a `BLOB` type (its "affinity" rules).
fn is_untyped(data_type: &str) -> bool {
    let t = data_type.to_ascii_uppercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    t.is_empty() || t == "ANY" || has(&["BLOB"]) && !has(&["INT", "CHAR", "CLOB", "TEXT"])
}

/// Only the type's name counts: `enum('habit')` lists words that are not a type.
fn is_binary_type(data_type: &str) -> bool {
    let name = data_type.split('(').next().unwrap_or_default().to_lowercase();
    ["blob", "binary", "bit"].iter().any(|b| name.contains(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::{GridModel, RowsData};
    use fastdb_core::db::{Cell, Kind, Outcome, edits};

    fn open() -> Box<dyn Driver> {
        let mut d = db::sqlite::connect(":memory:").unwrap();
        d.execute("CREATE TABLE person (id INTEGER PRIMARY KEY, name TEXT, note TEXT)", 1)
            .unwrap();
        d.execute("INSERT INTO person VALUES (1,'Ana',NULL),(2,'Bo',''),(3,'Cy','x')", 1)
            .unwrap();
        d
    }

    fn run(d: &mut dyn Driver, sql: &[&str], browse: bool) -> Result<RunOutput, RunFailure> {
        let statements: Vec<String> = sql.iter().map(|s| s.to_string()).collect();
        let browse = browse.then(|| ("main".to_string(), "person".to_string()));
        run_script(d, "main", &statements, &AtomicBool::new(false), browse, &mut None)
    }

    /// A connection a test can drop: `alive` is what `ping` answers, `open` what `in_transaction` answers.
    struct Fake {
        alive: bool,
        open: bool,
    }

    impl Driver for Fake {
        fn databases(&mut self) -> db::Result<Vec<String>> {
            unimplemented!()
        }
        fn tables(&mut self, _: &str) -> db::Result<Vec<String>> {
            unimplemented!()
        }
        fn columns(&mut self, _: &str, _: &str) -> db::Result<Vec<db::Column>> {
            unimplemented!()
        }
        fn use_db(&mut self, _: &str) -> db::Result<()> {
            Ok(())
        }
        fn execute(&mut self, sql: &str, _: usize) -> db::Result<Outcome> {
            match sql {
                "BAD" => Err("bad".into()),
                _ => Ok(Outcome::Affected(0)),
            }
        }
        fn current_db(&mut self) -> Option<String> {
            Some("staging".into())
        }
        fn execute_bound(&mut self, sql: &str, _: &[Cell]) -> db::Result<u64> {
            match sql {
                "BEGIN" => Ok(0),
                "INSERT" => Ok(1),
                "COMMIT" | "ROLLBACK" => Err("connection closed".into()),
                _ => unreachable!("{sql}"),
            }
        }
        fn canceller(&self) -> Box<dyn Fn() + Send + Sync> {
            Box::new(|| {})
        }
        fn ping(&mut self) -> bool {
            self.alive
        }
        fn in_transaction(&mut self) -> bool {
            self.open
        }
    }

    #[test]
    fn a_connection_lost_in_a_transaction_refuses_the_next_job_once() {
        let fake = |alive, open| -> Connected { Ok(Box::new(Fake { alive, open })) };
        // What a job was given, and the flag the tab is told.
        let job = || -> Job {
            Box::new(|d| Event::Ran {
                tab: 1,
                run: 1,
                result: Err(d.err().unwrap_or("ran").to_string().into()),
                in_transaction: false,
                database: None,
            })
        };
        let told = |event| match event {
            Event::Ran {
                result: Err(what),
                in_transaction,
                ..
            } => (what.message, in_transaction),
            _ => panic!("not a run"),
        };
        let (mut session, mut open) = (fake(true, true), false);
        let first = step(&mut session, &mut open, || panic!("alive: no reconnect"), job(), true);
        assert_eq!(told(first), ("ran".to_string(), true));
        session = fake(false, true);
        let next = step(&mut session, &mut open, || fake(true, false), job(), true);
        assert_eq!(told(next), (db::LOST.to_string(), false));
        let after = step(&mut session, &mut open, || panic!("alive: no reconnect"), job(), true);
        assert_eq!(told(after), ("ran".to_string(), false));
    }

    #[test]
    fn apply_refuses_to_use_a_replacement_session() {
        let mut session: Connected = Ok(Box::new(Fake {
            alive: false,
            open: false,
        }));
        let event = step(
            &mut session,
            &mut false,
            || panic!("Apply must never reconnect"),
            Box::new(|d| Event::Applied {
                tab: 1,
                run: 1,
                result: Err(d.err().unwrap().into()),
            }),
            false,
        );
        assert!(matches!(event, Event::Applied { result: Err(e), .. } if e == db::STALE_RESULT));
    }

    #[test]
    fn a_lost_commit_reply_is_reported_as_an_unknown_outcome() {
        let mut d = Fake {
            alive: true,
            open: false,
        };
        let stmts = [db::Stmt {
            sql: "INSERT".into(),
            params: vec![],
            one_row: true,
            real_params: vec![],
        }];
        assert_eq!(
            d.apply(&stmts, &AtomicBool::new(false), ("main", "person")),
            Err(db::APPLY_UNKNOWN.into())
        );
    }

    #[test]
    fn a_use_is_followed_even_when_a_later_statement_fails() {
        let mut d = Fake {
            alive: true,
            open: false,
        };
        let go = AtomicBool::new(false);
        let mut moved = None;
        let script = ["USE staging".to_string(), "BAD".to_string()];
        assert!(run_script(&mut d, "prod", &script, &go, None, &mut moved).is_err());
        assert_eq!(moved.as_deref(), Some("staging"));
        moved = None;
        assert!(run_script(&mut d, "prod", &script[1..], &go, None, &mut moved).is_err());
        assert_eq!(moved, None);
    }

    #[test]
    fn a_browse_that_has_more_rows_says_it_was_cut() {
        let mut d = open();
        d.execute("CREATE TABLE many (id INTEGER PRIMARY KEY)", 1).unwrap();
        d.execute(
            "INSERT INTO many WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 1001) \
             SELECT x FROM c",
            1,
        )
        .unwrap();
        let mut browse = |limit: usize| {
            let sql = vec![Kind::Sqlite.browse_sql("main", "many", limit)];
            let source = Some(("main".to_string(), "many".to_string()));
            let out = run_script(&mut *d, "main", &sql, &AtomicBool::new(false), source, &mut None).unwrap();
            let rows = out.rows.unwrap();
            (rows.rows.len(), rows.truncated)
        };
        assert_eq!(browse(db::BROWSE_ROWS + 1), (db::BROWSE_ROWS, true));
        assert_eq!(browse(db::BROWSE_ROWS), (db::BROWSE_ROWS, false));
    }

    #[test]
    fn a_script_shows_the_last_rows_and_sums_the_rest() {
        let mut d = open();
        let out = run(
            &mut *d,
            &[
                "UPDATE person SET note = 'y' WHERE id < 3",
                "SELECT id FROM person ORDER BY id",
            ],
            false,
        )
        .unwrap();
        assert_eq!(out.row_statement, Some(1));
        assert_eq!((out.statements, out.affected, out.rows.unwrap().rows.len()), (2, 2, 3));
    }

    #[test]
    fn an_error_identifies_its_statement() {
        let mut d = open();
        let e = run(&mut *d, &["SELECT 1", "SELEC 2"], false).err().unwrap();
        assert_eq!(e.statement, Some(1));
        let e = run(&mut *d, &["SELEC 2"], false).err().unwrap();
        assert_eq!(e.statement, Some(0));
    }

    #[test]
    fn a_stop_pressed_before_the_job_starts_runs_nothing() {
        let mut d = open();
        let delete = ["DELETE FROM person".to_string()];
        let out = run_script(&mut *d, "main", &delete, &AtomicBool::new(true), None, &mut None);
        assert_eq!(out.err(), Some(RunFailure::default()));
        let rows = run(&mut *d, &["SELECT * FROM person"], false).unwrap().rows.unwrap();
        assert_eq!(rows.rows.len(), 3);
    }

    #[test]
    fn stopping_a_long_query_ends_it_with_an_empty_message() {
        let mut d = open();
        let cancel = d.canceller();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let long =
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x < 4000000000) SELECT count(*) FROM c";
        let job = std::thread::spawn(move || run_script(&mut *d, "main", &[long.to_string()], &flag, None, &mut None));
        // What Session::stop does: raise the flag, then interrupt the statement that is running.
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::SeqCst);
        cancel();
        assert_eq!(job.join().unwrap().err(), Some(RunFailure::default()));
    }

    #[test]
    fn browsing_a_table_with_a_key_edits_and_applies_for_real() {
        let mut d = open();
        let out = run(&mut *d, &["SELECT * FROM person LIMIT 1000"], true).unwrap();
        let table = out.table.clone().unwrap();
        assert_eq!(table.pk, [0]);
        let grid = GridModel::new(RowsData::new(out.rows.unwrap(), out.table, Kind::Sqlite));
        assert!(grid.editable());
        grid.set_cell(0, 1, Some("Anna".into()));
        grid.set_cell(0, 2, Some("it's".into()));
        grid.delete_row(1);
        let at = grid.add_row();
        grid.set_cell(at, 0, Some("9".into()));
        grid.set_cell(at, 1, Some("Dee".into()));
        let stmts = edits::build(Kind::Sqlite, &table, &grid.edit_list()).unwrap();
        assert_eq!(stmts.len(), 3);
        assert_eq!(d.apply(&stmts, &AtomicBool::new(false), ("main", "person")).unwrap(), 3);
        let Outcome::Rows(r) = d.execute("SELECT id, name, note FROM person ORDER BY id", 10).unwrap() else {
            panic!()
        };
        let cell = |s: &str| -> Cell { Some(s.into()) };
        assert_eq!(
            r.rows,
            [
                vec![cell("1"), cell("Anna"), cell("it's")],
                vec![cell("3"), cell("Cy"), cell("x")],
                vec![cell("9"), cell("Dee"), None],
            ]
        );
    }

    #[test]
    fn a_typed_select_of_one_table_is_editable_but_other_queries_are_not() {
        let mut d = open();
        let t = run(&mut *d, &["SELECT * FROM person"], false).unwrap().table.unwrap();
        assert_eq!((t.table.as_str(), t.pk.clone()), ("person", vec![0]));
        // Joins, several statements and computed tables stay read-only.
        for q in ["SELECT * FROM person a JOIN person b ON a.id = b.id", "SELECT 1"] {
            assert!(run(&mut *d, &[q], false).unwrap().table.is_none(), "{q}");
        }
        assert!(
            run(&mut *d, &["SELECT 1", "SELECT * FROM person"], false)
                .unwrap()
                .table
                .is_none()
        );
    }

    #[test]
    fn only_real_columns_are_editable_and_the_key_must_be_selected() {
        let mut d = open();
        // An alias that reuses a real column's name must not be written to that column.
        let t = run(
            &mut *d,
            &["SELECT ID, name AS note, upper(name) AS up FROM person"],
            false,
        )
        .unwrap()
        .table
        .unwrap();
        assert_eq!((t.pk.clone(), t.locked.clone()), (vec![0], vec![false, true, true]));
        assert_eq!(t.columns[0], "id", "the table's own spelling is used to write");
        let t = run(&mut *d, &["SELECT name FROM person"], false)
            .unwrap()
            .table
            .unwrap();
        assert!(t.key_hidden && t.pk.is_empty());
        let grid = GridModel::new(RowsData::new(
            run(&mut *d, &["SELECT name FROM person"], false).unwrap().rows.unwrap(),
            Some(t),
            Kind::Sqlite,
        ));
        assert!(!grid.editable());
    }

    #[test]
    fn a_backslash_cannot_hide_a_union_on_sqlite() {
        let mut d = open();
        d.execute("CREATE TABLE u (id INTEGER PRIMARY KEY, name TEXT, note TEXT)", 1)
            .unwrap();
        d.execute("INSERT INTO u VALUES (2, 'from-u', NULL)", 1).unwrap();
        // SQLite ends the string at the `'` after the backslash, so the `UNION` is real.
        let sql = r"SELECT * FROM person WHERE name = 'C:\' UNION SELECT * FROM u -- don't";
        let out = run(&mut *d, &[sql], false).unwrap();
        assert_eq!(out.rows.unwrap().rows[0][1].as_deref(), Some("from-u"));
        assert!(out.table.is_none(), "a row of u must not be written to person");
    }

    #[test]
    fn a_temporary_table_that_shadows_a_real_one_is_read_only() {
        let mut d = open();
        d.execute("CREATE TEMP TABLE person (id INTEGER PRIMARY KEY, name TEXT)", 1)
            .unwrap();
        d.execute("INSERT INTO temp.person VALUES (1, 'temp')", 1).unwrap();
        assert!(run(&mut *d, &["SELECT * FROM person"], false).unwrap().table.is_none());
        let t = run(&mut *d, &["SELECT * FROM main.person"], false).unwrap().table;
        assert_eq!(t.unwrap().db, "main");
    }

    #[test]
    fn a_key_with_no_type_makes_the_table_read_only() {
        let mut d = open();
        // Both rows show as `1`: an edit of the number would find the text first.
        d.execute("CREATE TABLE u (id PRIMARY KEY, v TEXT)", 1).unwrap();
        d.execute("INSERT INTO u VALUES (1, 'number'), ('1', 'text')", 1)
            .unwrap();
        let t = run(&mut *d, &["SELECT * FROM u"], false).unwrap().table.unwrap();
        assert!(t.untyped_key && t.pk.is_empty());
        let t = run(&mut *d, &["SELECT * FROM person"], false).unwrap().table.unwrap();
        assert!(!t.untyped_key);
        for (ty, untyped) in [
            ("", true),
            ("blob", true),
            ("ANY", true),
            ("INT", false),
            ("TEXT", false),
        ] {
            assert_eq!(is_untyped(ty), untyped, "{ty}");
        }
    }

    #[test]
    fn binary_values_and_binary_types_are_locked() {
        let mut d = open();
        d.execute("UPDATE person SET note = x'00' WHERE id = 1", 1).unwrap();
        let t = run(&mut *d, &["SELECT * FROM person"], false).unwrap().table.unwrap();
        assert_eq!(t.locked, [false, false, true], "bytes in a TEXT column");
        for ty in ["BLOB", "varbinary(16)", "bit(1)", "long blob"] {
            assert!(is_binary_type(ty), "{ty}");
        }
        assert!(!is_binary_type("enum('habit','binary')"));
    }

    #[test]
    fn a_lossy_or_null_sqlite_key_makes_the_grid_read_only() {
        let mut d = open();
        d.execute("CREATE TABLE keys (id TEXT PRIMARY KEY, note TEXT)", 1)
            .unwrap();
        d.execute("INSERT INTO keys VALUES (x'41', 'blob'), ('0x41', 'text'), (NULL, 'null'), (CAST(x'FF' AS TEXT), 'invalid')", 1).unwrap();
        for value in ["blob", "null", "invalid"] {
            let query = format!("SELECT * FROM keys WHERE note = '{value}'");
            let table = run(&mut *d, &[&query], false).unwrap().table.unwrap();
            assert!(table.unsafe_key && table.pk.is_empty(), "{value}");
        }
        let table = run(&mut *d, &["SELECT * FROM keys WHERE note = 'text'"], false)
            .unwrap()
            .table
            .unwrap();
        assert_eq!(table.pk, [0]);
    }

    #[test]
    fn a_stale_edit_rolls_back_the_batch() {
        let mut d = open();
        d.execute("UPDATE person SET note = x'41' WHERE id = 2", 1).unwrap();
        let out = run(&mut *d, &["SELECT * FROM person ORDER BY id"], false).unwrap();
        let table = out.table.clone().unwrap();
        let grid = GridModel::new(RowsData::new(out.rows.unwrap(), out.table, Kind::Sqlite));
        grid.delete_row(0);
        grid.set_cell(1, 1, Some("Boris".into()));
        let stmts = edits::build(Kind::Sqlite, &table, &grid.edit_list()).unwrap();
        // The stored bytes became text with the same display value while the grid was open.
        d.execute("UPDATE person SET note = '0x41' WHERE id = 2", 1).unwrap();
        assert_eq!(
            d.apply(&stmts, &AtomicBool::new(false), ("main", "person")),
            Err(db::NOT_FOUND.into())
        );
        let Outcome::Rows(result) = d
            .execute("SELECT name, typeof(note) FROM person ORDER BY id", 10)
            .unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0][0].as_deref(), Some("Ana"));
        assert_eq!(result.rows[1][0].as_deref(), Some("Bo"));
        assert_eq!(result.rows[1][1].as_deref(), Some("text"));
    }

    #[test]
    fn apply_compares_real_and_binary_values_without_display_coercion() {
        let mut d = open();
        d.execute("CREATE TABLE sample (id REAL PRIMARY KEY, payload BLOB, note TEXT)", 1)
            .unwrap();
        d.execute("INSERT INTO sample VALUES (1.2345678901234567, x'FF', 'old')", 1)
            .unwrap();
        let out = run(&mut *d, &["SELECT * FROM sample"], false).unwrap();
        let table = out.table.clone().unwrap();
        let grid = GridModel::new(RowsData::new(out.rows.unwrap(), out.table, Kind::Sqlite));
        grid.set_cell(0, 2, Some("new".into()));
        let stmts = edits::build(Kind::Sqlite, &table, &grid.edit_list()).unwrap();
        assert_eq!(d.apply(&stmts, &AtomicBool::new(false), ("main", "person")), Ok(1));
    }

    #[test]
    fn a_table_without_a_primary_key_cannot_be_edited() {
        let mut d = open();
        d.execute("CREATE TABLE log (msg TEXT)", 1).unwrap();
        d.execute("INSERT INTO log VALUES ('a')", 1).unwrap();
        let statements = vec!["SELECT * FROM log".to_string()];
        let out = run_script(
            &mut *d,
            "main",
            &statements,
            &AtomicBool::new(false),
            Some(("main".into(), "log".into())),
            &mut None,
        )
        .unwrap();
        assert!(out.table.as_ref().unwrap().pk.is_empty());
        assert!(!GridModel::new(RowsData::new(out.rows.unwrap(), out.table, Kind::Sqlite)).editable());
    }
}

//! Saved connections: the dialog (add, edit, test, choose a file) and deleting one.
use super::*;

pub(super) enum SecretWrite {
    Set {
        id: String,
        label: String,
        password: String,
    },
    Delete(String),
}

pub(super) struct SecretWriter {
    queue: std::sync::mpsc::Sender<SecretWrite>,
    thread: std::thread::JoinHandle<()>,
}

impl SecretWriter {
    pub(super) fn finish(self) {
        drop(self.queue);
        let _ = self.thread.join();
    }
}

pub(super) fn queue_secret_write(app: &mut App, write: SecretWrite) {
    if app.fixture {
        return;
    }
    let queue = app.secret_writes.get_or_insert_with(|| {
        let weak = app.weak.clone();
        secret_writer(move |write| {
            let result = match write {
                SecretWrite::Set { id, label, password } => fastdb_core::secrets::set(&id, &label, &password),
                SecretWrite::Delete(id) => fastdb_core::secrets::delete(&id),
            };
            if let Err(e) = result {
                worker::push(&weak, Event::SecretFailed(e));
            }
        })
    });
    let _ = queue.queue.send(write);
}

fn secret_writer(mut write: impl FnMut(SecretWrite) + Send + 'static) -> SecretWriter {
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        for next in rx {
            write(next);
        }
    });
    SecretWriter { queue: tx, thread }
}

#[cfg(test)]
#[test]
fn a_password_removal_waits_for_the_previous_save() {
    let (resume, wait) = std::sync::mpsc::channel();
    let (done, results) = std::sync::mpsc::channel();
    let queue = secret_writer(move |write| match write {
        SecretWrite::Set { .. } => {
            wait.recv().unwrap();
            done.send("set").unwrap();
        }
        SecretWrite::Delete(_) => done.send("delete").unwrap(),
    });
    assert!(
        queue
            .queue
            .send(SecretWrite::Set {
                id: "id".into(),
                label: "test".into(),
                password: "test".into(),
            })
            .is_ok()
    );
    assert!(queue.queue.send(SecretWrite::Delete("id".into())).is_ok());
    resume.send(()).unwrap();
    queue.finish();
    assert_eq!(results.into_iter().collect::<Vec<_>>(), ["set", "delete"]);
}

#[cfg(test)]
#[test]
fn a_connection_password_is_deleted_only_after_settings_are_saved() {
    let mut app = App::new(Settings::default(), Default::default(), false);
    let (done, results) = std::sync::mpsc::channel();
    app.secret_writes = Some(secret_writer(move |write| {
        if let SecretWrite::Delete(id) = write {
            done.send(id).unwrap();
        }
    }));
    app.pending_secrets.push(SecretWrite::Delete("id".into()));
    assert!(!app.persist_settings(|_| Err(std::io::Error::other("disk full"))));
    assert!(matches!(app.pending_secrets.as_slice(), [SecretWrite::Delete(id)] if id == "id"));
    assert!(app.autosave(|_| Ok(())));
    app.secret_writes.take().unwrap().finish();
    assert_eq!(results.into_iter().collect::<Vec<_>>(), ["id"]);
}

pub(super) fn open_connection_dialog(app: &mut App, ui: &Main, ci: Option<usize>) {
    app.file_pick += 1;
    app.editing = ci.map(|i| app.settings.connections[i].id.clone());
    let cfg = ci.map_or_else(
        || ConnConfig {
            kind: Kind::MariaDb,
            host: "127.0.0.1".into(),
            port: 3306,
            ..Default::default()
        },
        |i| app.settings.connections[i].clone(),
    );
    ui.set_connect_editing(ci.is_some());
    ui.set_c_name(cfg.name.into());
    ui.set_c_kind(Kind::ALL.iter().position(|k| *k == cfg.kind).unwrap_or(0) as i32);
    ui.set_c_host(cfg.host.into());
    ui.set_c_port(if cfg.port == 0 {
        SharedString::default()
    } else {
        cfg.port.to_string().into()
    });
    ui.set_c_user(cfg.user.into());
    ui.set_c_password(SharedString::default());
    ui.set_c_database(cfg.database.into());
    ui.set_c_path(cfg.path.into());
    ui.set_c_has_password(ci.is_some());
    ui.set_c_forget_password(false);
    app.test_run += 1;
    app.tested_form = None;
    ui.set_c_testing(false);
    ui.set_c_test_ok(false);
    ui.set_c_test_message(SharedString::default());
    ui.set_connect_open(true);
}

/// The connection the dialog describes. Err: what is missing, in the dialog's own words.
fn config_from_dialog(app: &App, ui: &Main) -> Result<ConnConfig, SharedString> {
    let kind = Kind::ALL.get(ui.get_c_kind() as usize).copied().unwrap_or_default();
    let tr = ui.global::<Tr>();
    let (host, path) = (ui.get_c_host().trim().to_string(), ui.get_c_path().trim().to_string());
    if kind == Kind::Sqlite && path.is_empty() {
        return Err(tr.invoke_need_file());
    }
    if kind != Kind::Sqlite && host.is_empty() {
        return Err(tr.invoke_need_host());
    }
    let name = ui.get_c_name().trim().to_string();
    let id = app.editing.clone().unwrap_or_else(new_id);
    Ok(ConnConfig {
        name: if !name.is_empty() {
            name
        } else if kind == Kind::Sqlite {
            std::path::Path::new(&path)
                .file_name()
                .map_or(path.clone(), |n| n.to_string_lossy().into_owned())
        } else {
            host.clone()
        },
        id,
        kind,
        host,
        port: match ui.get_c_port().trim() {
            "" => kind.default_port(),
            _ if kind == Kind::Sqlite => 0,
            p => p.parse().map_err(|_| tr.invoke_bad_port())?,
        },
        user: ui.get_c_user().trim().to_string(),
        database: if kind == Kind::Sqlite {
            String::new()
        } else {
            ui.get_c_database().trim().to_string()
        },
        path: if kind == Kind::Sqlite { path } else { String::new() },
    })
}

/// An id no other connection has: the clock in nanoseconds.
fn new_id() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{t:x}")
}

/// Whether an edit changed nothing a session depends on.
pub(super) fn only_renamed(old: &ConnConfig, new: &ConnConfig) -> bool {
    ConnConfig {
        name: new.name.clone(),
        ..old.clone()
    } == *new
}

fn same_account(old: &ConnConfig, new: &ConnConfig) -> bool {
    let port = |c: &ConnConfig| if c.port == 0 { c.kind.default_port() } else { c.port };
    old.kind == new.kind && old.host == new.host && old.user == new.user && port(old) == port(new)
}

fn password_required(app: &App, ui: &Main, cfg: &ConnConfig) -> bool {
    cfg.kind != Kind::Sqlite
        && ui.get_c_password().is_empty()
        && !ui.get_c_forget_password()
        && app
            .cfg(&cfg.id)
            .is_some_and(|old| old.kind != Kind::Sqlite && !same_account(old, cfg))
}

fn connection_error(ui: &Main, message: SharedString) {
    ui.set_c_testing(false);
    ui.set_c_test_ok(false);
    ui.set_c_test_message(message);
}

#[derive(PartialEq)]
pub(super) struct TestForm {
    kind: i32,
    forget: bool,
    fields: [SharedString; 6],
}

impl TestForm {
    pub(super) fn from_ui(ui: &Main) -> Self {
        Self {
            kind: ui.get_c_kind(),
            forget: ui.get_c_forget_password(),
            fields: [
                ui.get_c_host(),
                ui.get_c_port(),
                ui.get_c_user(),
                ui.get_c_password(),
                ui.get_c_database(),
                ui.get_c_path(),
            ],
        }
    }
}

pub(super) fn invalidate_connection_test(app: &mut App, ui: &Main) {
    if app
        .tested_form
        .as_ref()
        .is_some_and(|form| !ui.get_connect_open() || *form != TestForm::from_ui(ui))
    {
        app.tested_form = None;
        app.test_run += 1;
        connection_error(ui, SharedString::default());
    }
}

pub(super) fn connect_save(app: &mut App, ui: &Main) {
    let mut cfg = match config_from_dialog(app, ui) {
        Ok(c) => c,
        Err(why) => {
            ui.set_c_test_ok(false);
            ui.set_c_test_message(why);
            return;
        }
    };
    if password_required(app, ui, &cfg) {
        connection_error(ui, ui.global::<Tr>().invoke_new_account_password());
        return;
    }
    let password = ui.get_c_password().to_string();
    // A new name alone leaves running queries and open transactions alone.
    if password.is_empty()
        && !ui.get_c_forget_password()
        && let Some(i) = app.conn_index(&cfg.id)
        && only_renamed(&app.settings.connections[i], &cfg)
    {
        app.settings.connections[i] = cfg;
        app.save_settings();
        ui.set_connect_open(false);
        refresh(app, ui);
        ui.invoke_focus_editor();
        return;
    }
    commit_typing(app, ui);
    let old_id = cfg.id.clone();
    if app
        .tabs
        .iter()
        .any(|t| t.conn.as_ref() == Some(&old_id) && t.pending() > 0)
    {
        connection_error(ui, ui.global::<Tr>().invoke_finish_pending());
        return;
    }
    app.stop_connection(&old_id);
    let old = app.cfg(&old_id);
    let reset_database =
        old.is_some_and(|old| !same_account(old, &cfg) || old.path != cfg.path || old.database != cfg.database);
    let retire_secret = old.is_some_and(|old| {
        (old.kind != Kind::Sqlite || cfg.kind != Kind::Sqlite)
            && (!same_account(old, &cfg) || ui.get_c_forget_password())
    });
    if retire_secret {
        // A fresh keyring ID prevents a new endpoint from reading the old password even if FastDB
        // exits between saving the connection and changing the password in the keyring.
        cfg.id = new_id();
        app.typed_passwords.remove(&old_id);
        app.pending_secrets.push(SecretWrite::Delete(old_id.clone()));
    }
    if !ui.get_c_forget_password() && !password.is_empty() && cfg.kind != Kind::Sqlite {
        app.typed_passwords.insert(cfg.id.clone(), password.clone());
        app.pending_secrets.push(SecretWrite::Set {
            id: cfg.id.clone(),
            label: cfg.name.clone(),
            password,
        });
    }
    match app.conn_index(&old_id) {
        Some(i) => app.settings.connections[i] = cfg.clone(),
        None => app.settings.connections.push(cfg.clone()),
    }
    app.nodes.remove(&old_id);
    for t in app.tabs.iter_mut().filter(|t| t.conn.as_ref() == Some(&old_id)) {
        t.conn = Some(cfg.id.clone());
        t.session = None;
        // shortcut: saving a connection rolls back its tabs' open transactions without asking; ask first if it bites.
        t.in_transaction = false;
        t.run += 1;
        t.running = false;
        t.shown = Shown::Nothing;
        t.last = None;
        t.result_job = None;
        t.result_statement = None;
        t.status_left = SharedString::default();
        t.status_right = SharedString::default();
        if reset_database {
            t.db.clone_from(&cfg.database);
            t.browse = None;
        }
    }
    for t in app.closed.iter_mut().filter(|t| t.conn == old_id) {
        t.conn.clone_from(&cfg.id);
        if reset_database {
            t.db.clone_from(&cfg.database);
        }
    }
    // A tab that had no connection (the first one, before any was saved) takes this one.
    for t in app.tabs.iter_mut().filter(|t| t.conn.is_none()) {
        t.conn = Some(cfg.id.clone());
    }
    ui.set_connect_open(false);
    app.nodes.insert(cfg.id.clone(), ConnNode::default());
    // The sidebar goes to the connection that was just saved or edited.
    show_connection(app, ui, Some(cfg.id.clone()));
    refresh(app, ui);
    ui.invoke_focus_editor();
}

pub(super) fn connect_test(app: &mut App, ui: &Main) {
    let cfg = match config_from_dialog(app, ui) {
        Ok(c) => c,
        Err(why) => {
            ui.set_c_test_ok(false);
            ui.set_c_test_message(why);
            return;
        }
    };
    if password_required(app, ui, &cfg) {
        connection_error(ui, ui.global::<Tr>().invoke_new_account_password());
        return;
    }
    let forget = ui.get_c_forget_password();
    let typed = if forget {
        String::new()
    } else {
        ui.get_c_password().to_string()
    };
    let editing = app
        .cfg(&cfg.id)
        .filter(|old| !forget && same_account(old, &cfg))
        .map(|old| old.id.clone());
    let weak = app.weak.clone();
    // Sessions use a password typed this run before asking the keyring, so Test does too.
    let remembered = editing.as_ref().and_then(|id| app.typed_passwords.get(id)).cloned();
    ui.set_c_testing(true);
    ui.set_c_test_ok(false);
    ui.set_c_test_message(SharedString::default());
    app.test_run += 1;
    app.tested_form = Some(TestForm::from_ui(ui));
    let run = app.test_run;
    std::thread::spawn(move || {
        // Empty on an existing connection means "keep the saved one", so that is the one to try.
        let password = match (typed.is_empty(), editing, cfg.kind) {
            (true, Some(id), kind) if kind != Kind::Sqlite => {
                remembered.map_or_else(|| fastdb_core::secrets::get(&id).map(Option::unwrap_or_default), Ok)
            }
            (_, _, Kind::Sqlite) => Ok(String::new()),
            _ => Ok(typed),
        };
        // As a session does, an unreadable keyring still tries with no password. If that fails, say why the saved one
        // was not used, or the server's "access denied" reads as a wrong password.
        let (password, keyring) = match password {
            Ok(p) => (p, None),
            Err(e) => (String::new(), Some(e)),
        };
        let result = db::connect(&cfg, &password)
            .map(|_| ())
            .map_err(|e| keyring.into_iter().chain([e]).collect::<Vec<_>>().join("\n"));
        worker::push(&weak, Event::Tested { run, result });
    });
}

pub(super) fn connect_choose_file(app: &mut App) {
    app.file_pick += 1;
    let request = app.file_pick;
    let weak = app.weak.clone();
    std::thread::spawn(move || {
        let picked = rfd::FileDialog::new()
            .pick_file()
            .map(|p| p.to_string_lossy().into_owned());
        if let Some(p) = picked {
            worker::push(&weak, Event::PickedFile { request, path: p });
        }
    });
}

pub(super) fn delete_connection(app: &mut App, ui: &Main, id: &str) {
    if app.cfg(id).is_some_and(|c| c.kind != Kind::Sqlite) {
        app.pending_secrets.push(SecretWrite::Delete(id.to_owned()));
    }
    app.forget_connection(id);
    let next = if app.side.as_deref() == Some(id) {
        app.settings.connections.first().map(|c| c.id.clone())
    } else {
        app.side.clone()
    };
    show_connection(app, ui, next);
    refresh(app, ui);
}

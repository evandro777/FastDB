use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use code_edit_slint::keys::{Clipboard, KeyOutcome, ctrl_letter, handle_key, special_key};
use fastdb_core::settings::{SavedTab, Settings};
use fastdb_core::{
    completion::{self, Suggestion},
    db::{self, BROWSE_ROWS, ConnConfig, Kind, edits},
    editor::{Editor, FrameOpts, Mods, Rect, RowSpan},
    highlight, sql,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, platform::Key as SlintKey};

slint::include_modules!();

mod connections;
#[cfg(debug_assertions)]
mod fixtures;
mod grid;
mod instance;
mod running;
mod suggest;
mod tree;
mod worker;

use connections::{connect_choose_file, connect_save, connect_test, delete_connection, open_connection_dialog};
use grid::{GridModel, RowsData};
use running::{ran, run, run_bound, stop, submit};
use suggest::{accept_completion, update_completion};
use tree::{
    browse, ensure_databases, load_tables, refresh_tree, reload_connection, show_connection, tree_action, tree_clicked,
};
use worker::{EVENTS, Event, Session};

const MULTI_CLICK: Duration = Duration::from_millis(400);
const CLOSED_TAB_LIMIT: usize = 20;
const CLOSED_TEXT_LIMIT: usize = 16 * 1024 * 1024;
/// What a tab shows below its editor.
enum Shown {
    Nothing,
    Rows(Rc<GridModel>),
    Message(String),
    Error(worker::RunFailure),
}

struct QueryTab {
    id: u64,
    number: u32,
    /// A custom title (including table browses); tabs without one are "Query N".
    title: Option<String>,
    editor: Editor,
    statement_ranges: StatementRanges,
    scroll: f32,
    /// The connection id this tab runs on.
    conn: Option<String>,
    db: String,
    /// Opened on the first run, so an unused tab costs no connection.
    session: Option<Session>,
    /// Counts runs: an answer from an older one is ignored.
    run: u64,
    running: bool,
    /// The session had a transaction open after its last run: closing it would undo that work.
    in_transaction: bool,
    shown: Shown,
    status_left: SharedString,
    status_right: SharedString,
    /// The `SELECT *` this tab was opened with, as (sql, database, table): while the text is unchanged its result can
    /// be edited.
    browse: Option<(String, String, String)>,
    /// What produced the result on screen: the reload after Apply sends exactly this, never the editor's text of now.
    last: Option<Rc<Job>>,
    result_job: Option<Rc<Job>>,
    result_statement: Option<usize>,
}

struct TabSaveState {
    id: u64,
    revision: u64,
    conn: Option<String>,
    db: String,
    title: Option<String>,
}

impl TabSaveState {
    fn matches(&self, tab: &QueryTab) -> bool {
        self.id == tab.id
            && self.revision == tab.editor.buf.revision()
            && self.conn == tab.conn
            && self.db == tab.db
            && self.title == tab.title
    }
}

#[derive(Default)]
struct StatementRanges {
    key: Option<(u64, bool)>,
    ranges: Vec<std::ops::Range<usize>>,
    routine: Option<usize>,
}

/// Each bind parameter asked for, with its value.
type Values = Vec<(String, String)>;

/// One run of a tab.
#[derive(Clone, PartialEq, Debug)]
struct Job {
    statements: Vec<String>,
    database: String,
    /// (database, table) of a table browse.
    browse: Option<(String, String)>,
    origin: Option<(u64, Vec<std::ops::Range<usize>>)>,
}

impl QueryTab {
    fn grid(&self) -> Option<&Rc<GridModel>> {
        match &self.shown {
            Shown::Rows(g) => Some(g),
            _ => None,
        }
    }

    fn pending(&self) -> usize {
        self.grid().map_or(0, |g| g.pending())
    }
}

/// One connection in the tree. The saved settings are in `Settings::connections`; this is what was found on the server.
#[derive(Default)]
struct ConnNode {
    /// Which session was asked: an answer from an earlier one (other settings, an older reload) is dropped.
    run: u64,
    loading: bool,
    error: Option<String>,
    dbs: Vec<DbNode>,
    /// The session that lists databases and tables, apart from the ones the query tabs own.
    session: Option<Session>,
}

#[derive(Default)]
struct DbNode {
    name: String,
    expanded: bool,
    loading: bool,
    loaded: bool,
    error: Option<String>,
    tables: Vec<String>,
    schema: Vec<(String, String)>,
    schema_columns_loaded: Vec<String>,
    schema_loading: bool,
    schema_loaded: bool,
    schema_generation: u64,
}

impl DbNode {
    /// Completion reads tables and columns again; an answer still on its way (an older generation) is dropped.
    fn forget_schema(&mut self, generation: u64) {
        self.schema_generation = generation;
        self.schema_loading = false;
        self.schema_loaded = false;
        self.schema.clear();
        self.schema_columns_loaded.clear();
    }
}

/// Which thing a tree row stands for (indexes into `Settings::connections`, then its databases and tables).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Node {
    Db(usize, usize),
    Table(usize, usize, usize),
    Text,
}

/// A question waiting for its answer.
enum Confirm {
    DeleteConnection(String),
    CloseTab(u64),
    DiscardChanges {
        tab: u64,
        grid: i32,
    },
    RunWithoutWhere {
        tab: u64,
        job: Job,
    },
    /// Close the window although edits are pending.
    Quit,
    QuitUnsaved,
    /// Only informs: the dialog has an OK and nothing to do after it.
    Info,
}

struct App {
    settings: Settings,
    tab_save_state: Vec<TabSaveState>,
    settings_dirty: bool,
    settings_load_error: Option<SharedString>,
    /// A fixture run (scripts/ui-snapshot.sh) never writes the real settings.
    fixture: bool,
    weak: slint::Weak<Main>,
    tabs: Vec<QueryTab>,
    active: usize,
    next_tab_id: u64,
    nodes: std::collections::HashMap<String, ConnNode>,
    /// What each row of the tree stands for, in the order of `Main.tree`.
    rows: Vec<Node>,
    selected: Option<Node>,
    /// The connection the sidebar shows (its id): the tree lists this one only.
    side: Option<String>,
    /// Stable id of the tab being renamed, even if the visible strip changes.
    renaming: Option<u64>,
    /// The width of the editor in columns (it wraps there).
    cols: usize,
    last_press: Option<(Instant, i32, i32, u8)>,
    /// The button is down from an Alt+click: dragging it would drop the extra carets.
    alt_press: bool,
    last_tab_click: Option<(Instant, u64)>,
    confirm: Option<Confirm>,
    /// The statements the Apply dialog is showing, kept to run them when it is confirmed.
    to_apply: Option<(u64, i32, Vec<db::Stmt>)>,
    apply_generation: u64,
    /// What is in the open cell editor and not yet a pending change: (tab id, row, column, text).
    typing: Option<(u64, usize, usize, String)>,
    /// The connection the dialog is editing (None: a new one).
    editing: Option<String>,
    /// Passwords typed in the connection dialog this run, by connection id. A new session uses one as it is: the
    /// keyring is being written on another thread at that moment and may not have it yet, and a desktop with no
    /// keyring would otherwise lose it at once. Kept in memory only, and dropped when the connection is deleted.
    typed_passwords: std::collections::HashMap<String, String>,
    secret_writes: Option<connections::SecretWriter>,
    pending_secrets: Vec<connections::SecretWrite>,
    /// Tabs closed this run, newest last, for Ctrl+Shift+T.
    closed: Vec<SavedTab>,
    /// The one model behind the sidebar tree, kept for the whole run (see `sync_rows`).
    tree_model: Rc<VecModel<TreeRow>>,
    completion: Vec<Suggestion>,
    completion_open: bool,
    /// Closed since the last request for suggestions: columns that arrive late must not open it again.
    completion_dismissed: bool,
    schema_generation: u64,
    /// What the find bar (Ctrl+F) is looking for.
    find: String,
    table_filter: String,
    /// A run waiting for its `:name` values: the tab, the job as typed, and each name with its value.
    binding: Option<(u64, Job, Values)>,
    /// Which connection test the dialog is waiting for.
    test_run: u64,
    tested_form: Option<connections::TestForm>,
    file_pick: u64,
    /// The last value given to each parameter, until the app quits. Memory only: a value can be private.
    bind_values: std::collections::HashMap<String, String>,
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

impl App {
    fn new(settings: Settings, weak: slint::Weak<Main>, fixture: bool) -> Self {
        // The sidebar opens on the connection it showed last, or the first one.
        let side = settings
            .connections
            .iter()
            .find(|c| c.id == settings.last_connection)
            .or(settings.connections.first())
            .map(|c| c.id.clone());
        let mut app = Self {
            side,
            settings,
            tab_save_state: Vec::new(),
            settings_dirty: false,
            settings_load_error: None,
            fixture,
            weak,
            tabs: Vec::new(),
            active: 0,
            next_tab_id: 1,
            nodes: Default::default(),
            rows: Vec::new(),
            selected: None,
            renaming: None,
            cols: 80,
            last_press: None,
            alt_press: false,
            last_tab_click: None,
            confirm: None,
            to_apply: None,
            apply_generation: 0,
            typing: None,
            editing: None,
            typed_passwords: Default::default(),
            secret_writes: None,
            pending_secrets: Vec::new(),
            closed: Vec::new(),
            tree_model: Rc::default(),
            completion: Vec::new(),
            completion_open: false,
            completion_dismissed: false,
            schema_generation: 0,
            find: String::new(),
            table_filter: String::new(),
            binding: None,
            test_run: 0,
            tested_form: None,
            file_pick: 0,
            bind_values: Default::default(),
        };
        // A fixture run shows canned data, never the real saved tabs. A tab whose connection was deleted is dropped.
        // Cloned, not taken: any save during the run (theme, connection) must keep them on disk until a normal exit.
        let saved = app.settings.tabs.clone();
        for t in saved.into_iter().filter(|_| !fixture) {
            // An empty id: text typed before there was any connection.
            if t.conn.is_empty() || app.conn_index(&t.conn).is_some() {
                let conn = Some(t.conn).filter(|c| !c.is_empty());
                app.add_tab(conn, t.db, &t.text, t.title);
            }
        }
        app.sync_tabs();
        app
    }

    /// Saves when the tabs differ from what was saved (true if it did). Called on a timer, so a crash or a logout
    /// loses only the last few seconds of typing.
    fn autosave(&mut self, write: impl FnOnce(&Settings) -> std::io::Result<()>) -> bool {
        if self.tab_save_state.len() != self.tabs.len()
            || !self
                .tab_save_state
                .iter()
                .zip(&self.tabs)
                .all(|(saved, tab)| saved.matches(tab))
        {
            self.update_saved_tabs();
        }
        if !self.settings_dirty {
            return false;
        }
        self.persist_settings(write)
    }

    /// Saves the settings with the current connection and tabs.
    fn save_settings(&mut self) -> bool {
        self.update_saved_tabs();
        self.persist_settings(Settings::save)
    }

    fn update_saved_tabs(&mut self) {
        self.tab_save_state = self
            .tabs
            .iter()
            .map(|tab| TabSaveState {
                id: tab.id,
                revision: tab.editor.buf.revision(),
                conn: tab.conn.clone(),
                db: tab.db.clone(),
                title: tab.title.clone(),
            })
            .collect();
        let current = self.persisted_tabs().map(|tab| {
            (
                tab.conn.as_deref().unwrap_or_default(),
                tab.db.as_str(),
                tab.title.as_deref(),
                tab.editor.buf.text(),
            )
        });
        let saved = self.settings.tabs.iter().map(|tab| {
            (
                tab.conn.as_str(),
                tab.db.as_str(),
                tab.title.as_deref(),
                tab.text.as_str(),
            )
        });
        if current.ne(saved) {
            self.settings.tabs = self.saved_tabs();
            self.settings_dirty = true;
        }
    }

    fn save_window(&mut self, ui: &Main) -> bool {
        self.settings.maximized = ui.window().is_maximized();
        if let Some((w, h, x, y)) = instance::normal_geometry(ui.window()) {
            let s = &mut self.settings;
            (s.width, s.height, s.x, s.y) = (w, h, Some(x), Some(y));
        }
        self.settings.theme = theme_name(ui.get_color_scheme_index()).into();
        self.settings.sidebar_width = ui.get_sidebar_width();
        self.save_settings()
    }

    fn can_quit(&mut self, ui: &Main) -> bool {
        if self.save_window(ui) {
            return true;
        }
        let tr = ui.global::<Tr>();
        ask(
            self,
            ui,
            Confirm::QuitUnsaved,
            tr.invoke_quit_title(),
            ui.get_settings_save_error(),
            tr.invoke_quit_label(),
        );
        false
    }

    fn persist_settings(&mut self, write: impl FnOnce(&Settings) -> std::io::Result<()>) -> bool {
        self.settings.last_connection = self.side.clone().unwrap_or_default();
        if let Some(reason) = &self.settings_load_error {
            self.settings_dirty = true;
            if let Some(ui) = self.weak.upgrade() {
                ui.set_settings_save_error(reason.clone());
            }
            return false;
        }
        let error = if self.fixture {
            None
        } else {
            write(&self.settings).err()
        };
        self.settings_dirty = error.is_some();
        if !self.settings_dirty {
            for write in std::mem::take(&mut self.pending_secrets) {
                connections::queue_secret_write(self, write);
            }
        }
        if let Some(ui) = self.weak.upgrade() {
            ui.set_settings_save_error(error.map_or_else(SharedString::default, |e| {
                ui.global::<Tr>().invoke_settings_save_failed(e.to_string().into())
            }));
        }
        !self.settings_dirty
    }

    fn saved_tabs(&self) -> Vec<SavedTab> {
        self.persisted_tabs()
            .map(|t| SavedTab {
                conn: t.conn.clone().unwrap_or_default(),
                db: t.db.clone(),
                title: t.title.clone(),
                text: t.editor.buf.text().to_string(),
            })
            .collect()
    }

    fn persisted_tabs(&self) -> impl Iterator<Item = &QueryTab> {
        self.tabs
            .iter()
            .filter(|tab| !tab.editor.buf.text().trim().is_empty() || tab.title.is_some())
    }

    /// The active tab's grid, unless it is running: an edit made then would be thrown away, and a second Apply
    /// would repeat.
    fn editable_grid(&mut self) -> Option<Rc<GridModel>> {
        let tab = self.tab();
        if tab.running {
            return None;
        }
        tab.grid().cloned()
    }

    /// Turns what is still in the cell editor into a pending change (true if there was something), before anything
    /// that would throw it away. Without this a run or a tab switch loses what was typed, with no word.
    fn commit_typing(&mut self) -> bool {
        let Some((id, row, col, text)) = self.typing.take() else {
            return false;
        };
        let Some(tab) = self.tabs.iter().find(|t| t.id == id && !t.running) else {
            return false;
        };
        let Some(grid) = tab.grid() else { return false };
        grid.set_cell(row, col, Some(text));
        grid.renumber();
        true
    }

    /// Removes a saved connection and everything open on it (dropping a tab closes its session).
    fn forget_connection(&mut self, id: &str) {
        self.stop_connection(id);
        self.settings.connections.retain(|c| c.id != id);
        self.nodes.remove(id);
        self.typed_passwords.remove(id);
        self.selected = None;
        self.tabs.retain(|t| t.conn.as_deref() != Some(id));
        self.closed.retain(|t| t.conn != id);
        self.save_settings();
    }

    fn remember_closed(&mut self, conn: String, tab: &QueryTab) {
        let text = tab.editor.buf.text();
        if text.len() > CLOSED_TEXT_LIMIT {
            return;
        }
        let mut bytes = text.len() + self.closed.iter().map(|tab| tab.text.len()).sum::<usize>();
        while self.closed.len() >= CLOSED_TAB_LIMIT || bytes > CLOSED_TEXT_LIMIT {
            bytes -= self.closed.remove(0).text.len();
        }
        self.closed.push(SavedTab {
            conn,
            db: tab.db.clone(),
            title: tab.title.clone(),
            text: text.to_string(),
        });
    }

    /// What to send after an Apply: the query that made the grid (always a single SELECT), never the editor's text.
    fn reload_job(&self, tab_id: u64) -> Option<(usize, Job)> {
        let i = self.tabs.iter().position(|t| t.id == tab_id)?;
        Some((i, self.tabs[i].last.as_deref()?.clone()))
    }

    /// Stops what is running on the tabs of a connection that is about to lose its sessions.
    fn stop_connection(&self, conn: &str) {
        for t in self.tabs.iter().filter(|t| t.conn.as_deref() == Some(conn)) {
            if let (true, Some(s)) = (t.running, &t.session) {
                s.stop();
            }
        }
    }

    fn conn_index(&self, id: &str) -> Option<usize> {
        self.settings.connections.iter().position(|c| c.id == id)
    }

    fn cfg(&self, id: &str) -> Option<&ConnConfig> {
        self.settings.connections.iter().find(|c| c.id == id)
    }

    /// Adds a tab and makes it the active one. A new tab runs where the last one did.
    fn add_tab(&mut self, conn: Option<String>, db: String, text: &str, title: Option<String>) -> usize {
        let mut editor = Editor::new(text, self.cols);
        editor.set_name("query.sql");
        editor.set_default_tab(self.settings.indent.into());
        let conn = conn.or_else(|| self.settings.connections.first().map(|c| c.id.clone()));
        // Numbered within its connection, so the first tab of a connection is always "Query 1".
        let number = self
            .tabs
            .iter()
            .filter(|t| t.conn == conn)
            .map(|t| t.number)
            .max()
            .unwrap_or(0)
            + 1;
        self.tabs.push(QueryTab {
            id: self.next_tab_id,
            number,
            title,
            editor,
            statement_ranges: StatementRanges::default(),
            scroll: 0.0,
            conn,
            db,
            session: None,
            run: 0,
            running: false,
            in_transaction: false,
            shown: Shown::Nothing,
            status_left: SharedString::default(),
            status_right: SharedString::default(),
            browse: None,
            last: None,
            result_job: None,
            result_statement: None,
        });
        self.next_tab_id += 1;
        self.active = self.tabs.len() - 1;
        self.active
    }

    /// The tabs of the connection the sidebar shows (indices into `tabs`): the strip lists only these.
    fn visible(&self) -> Vec<usize> {
        (0..self.tabs.len())
            .filter(|&i| self.tabs[i].conn == self.side)
            .collect()
    }

    /// Makes the active tab one of the shown connection's, opening a first one when it has none.
    fn sync_tabs(&mut self) {
        if self.tabs.get(self.active).is_some_and(|t| t.conn == self.side) {
            return;
        }
        match self.visible().last() {
            Some(&i) => self.active = i,
            None => {
                let db = self.side.as_deref().map(|id| self.default_db(id)).unwrap_or_default();
                self.add_tab(self.side.clone(), db, "", None);
            }
        }
    }

    fn close_completion(&mut self) {
        self.completion.clear();
        self.completion_open = false;
        self.completion_dismissed = true;
    }

    fn tab(&mut self) -> &mut QueryTab {
        &mut self.tabs[self.active]
    }

    fn tab_by_id(&mut self, id: u64) -> Option<&mut QueryTab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// What the database box lists for the active tab. The tab's own database is there even when the list is not
    /// loaded or is older than it (a `USE` of a new one): the box must never name another. It goes last, so the other
    /// positions still match the connection's list.
    fn db_choices(&self) -> Vec<String> {
        let tab = &self.tabs[self.active];
        let mut dbs: Vec<String> = tab
            .conn
            .as_ref()
            .and_then(|id| self.nodes.get(id))
            .map(|n| n.dbs.iter().map(|d| d.name.clone()).collect())
            .unwrap_or_default();
        if !tab.db.is_empty() && !dbs.contains(&tab.db) {
            dbs.push(tab.db.clone());
        }
        dbs
    }

    /// The database a tab starts in: the one the connection names, else the first that is not the server's own.
    fn default_db(&self, conn: &str) -> String {
        let (Some(cfg), Some(node)) = (self.cfg(conn), self.nodes.get(conn)) else {
            return String::new();
        };
        let has = |n: &str| node.dbs.iter().any(|d| d.name == n);
        if has(&cfg.database) {
            return cfg.database.clone();
        }
        let own = ["information_schema", "performance_schema", "mysql", "sys"];
        node.dbs
            .iter()
            .find(|d| !own.contains(&d.name.as_str()))
            .or(node.dbs.first())
            .map_or_else(String::new, |d| d.name.clone())
    }
}

// ----- what the window shows -----

/// Pushes what the editor holds into the window: the row count, the colored rows in view, the selection and the caret.
fn show_editor(ui: &Main, editor: &mut Editor) {
    let opts = FrameOpts {
        ligatures: true,
        wrap: true,
        finding: ui.get_find_open(),
        ..Default::default()
    };
    let first = ui.get_first_row().max(0) as usize;
    let f = editor.frame(first, ui.get_visible_rows().max(0) as usize, &opts);
    let span = |s: RowSpan| Span {
        row: s.row as i32,
        col: s.col as i32,
        text: s.text.into(),
        role: s.role as i32,
        emoji: s.emoji,
    };
    let rects = |list: Vec<Rect>| {
        model(
            list.into_iter()
                .map(|r| SelRect {
                    row: r.row as i32,
                    col: r.col as i32,
                    len: r.len as i32,
                })
                .collect(),
        )
    };
    ui.set_total_rows(f.total_rows as i32);
    ui.set_max_cols(f.max_cols as i32);
    ui.set_spans(model(f.spans.into_iter().map(span).collect()));
    ui.set_marks(model(f.marks.into_iter().map(span).collect()));
    ui.set_tab_marks(rects(f.tabs));
    ui.set_selection(rects(f.selection));
    ui.set_has_selection(editor.buf.selection().is_some());
    ui.set_carets(rects(f.carets));
    ui.set_brackets(rects(f.brackets));
    ui.set_matches(rects(f.matches));
    ui.set_caret_row(f.caret_row as i32);
    ui.set_caret_col(f.caret_col as i32);
}

fn refresh_editor(app: &mut App, ui: &Main) {
    let cols = app.cols.max(1);
    let esc = app.tabs[app.active]
        .conn
        .as_ref()
        .and_then(|id| app.cfg(id))
        .is_none_or(|cfg| cfg.kind.backslash_escapes());
    let tab = app.tab();
    tab.editor.set_cols(cols);
    show_editor(ui, &mut tab.editor);
    let buf = &tab.editor.buf;
    let cache = &mut tab.statement_ranges;
    let key = (buf.revision(), esc);
    if cache.key != Some(key) {
        cache.key = Some(key);
        cache.ranges = sql::split(buf.text(), esc);
        cache.routine = sql::first_body(buf.text(), esc);
    }
    let first = ui.get_first_row().max(0) as usize;
    let count = ui.get_visible_rows().max(0) as usize;
    let marks = if buf.selection().is_none() {
        sql::at_in(buf.text(), buf.cursor(), &cache.ranges)
            .filter(|range| cache.routine.is_none_or(|body| range.start < body))
            .into_iter()
            .flat_map(|range| tab.editor.rects(range, first.saturating_sub(3), first + count + 3))
            .map(|rect| rect.row as i32)
            .collect()
    } else {
        Vec::new()
    };
    ui.set_statement_rows(model(marks));
    refresh_result_context(app, ui);
    ui.set_completions(model(app.completion.iter().map(|s| s.name.as_str().into()).collect()));
    ui.set_completion_kinds(model(
        app.completion
            .iter()
            .map(|s| match s.category {
                completion::Category::Table => 2,
                completion::Category::Field => 3,
                completion::Category::Function => 4,
                completion::Category::Keyword => 5,
            })
            .collect(),
    ));
}

fn refresh_tabs(app: &App, ui: &Main) {
    let tr = ui.global::<Tr>();
    let visible = app.visible();
    let mut x = 0.0;
    let tabs: Vec<TabInfo> = visible
        .iter()
        .map(|&i| &app.tabs[i])
        .map(|t| {
            let title: SharedString = t
                .title
                .as_deref()
                .map_or_else(|| tr.invoke_query_title(t.number as i32), SharedString::from);
            let pending = t.pending() > 0;
            let mut label = title.clone();
            if t.running {
                label = tr.invoke_tab_running(label);
            }
            if pending {
                label = tr.invoke_tab_pending(label);
            }
            if t.in_transaction {
                label = tr.invoke_tab_transaction(label);
            }
            // Reserve space for the indicators so a status change does not move the close button.
            let width = (title.chars().take(24).count() as f32 * 8.0 + 78.0).clamp(110.0, 252.0);
            let tab = TabInfo {
                title,
                label,
                x,
                width,
                busy: t.running,
                pending,
                transaction: t.in_transaction,
            };
            x += width;
            tab
        })
        .collect();
    let open = tabs
        .iter()
        .enumerate()
        .map(|(i, tab): (usize, &TabInfo)| ClosedTabInfo {
            history_index: i as i32,
            title: tab.label.clone(),
            connection: SharedString::default(),
            database: SharedString::default(),
        })
        .collect();
    ui.set_open_tabs(model(open));
    ui.set_tabs(model(tabs));
    ui.set_active_tab(visible.iter().position(|&i| i == app.active).unwrap_or(0) as i32);
    ui.invoke_reveal_active_tab();
    let closed = app
        .closed
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(history_index, tab)| {
            let connection = app.settings.connections.iter().find(|c| c.id == tab.conn)?;
            let title = tab
                .title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .or_else(|| tab.text.lines().find(|line| !line.trim().is_empty()))
                .map(str::trim)
                .filter(|title| !title.is_empty())
                .map_or_else(|| tr.invoke_query().to_string(), str::to_string);
            Some(ClosedTabInfo {
                history_index: history_index as i32,
                title: title.into(),
                connection: connection.name.as_str().into(),
                database: tab.db.as_str().into(),
            })
        })
        .collect();
    ui.set_closed_tabs(model(closed));
}

fn rename_tab(app: &mut App, ui: &Main, visible_index: i32) {
    let Some(&index) = app.visible().get(visible_index as usize) else {
        return;
    };
    let tab = &app.tabs[index];
    let name = tab
        .title
        .clone()
        .unwrap_or_else(|| ui.global::<Tr>().invoke_query_title(tab.number as i32).to_string());
    app.renaming = Some(tab.id);
    ui.set_rename_text(name.into());
    ui.set_rename_open(true);
}

fn rename_saved(app: &mut App, ui: &Main, name: &str) {
    let Some(id) = app.renaming.take() else { return };
    let Some(tab) = app.tabs.iter_mut().find(|t| t.id == id) else {
        return;
    };
    let name = name.trim();
    tab.title = (!name.is_empty()).then(|| name.to_string());
    app.save_settings();
    refresh_tabs(app, ui);
}

/// The connection and database pickers of the active tab.
fn refresh_toolbar(app: &App, ui: &Main) {
    let tab = &app.tabs[app.active];
    ui.set_conn_names(model(
        app.settings
            .connections
            .iter()
            .map(|c| SharedString::from(&c.name))
            .collect(),
    ));
    ui.set_side_index(app.side.as_ref().and_then(|id| app.conn_index(id)).unwrap_or(0) as i32);
    let dbs = app.db_choices();
    ui.set_db_index(dbs.iter().position(|d| *d == tab.db).unwrap_or(0) as i32);
    ui.set_db_names(model(dbs.into_iter().map(SharedString::from).collect()));
    ui.set_running(tab.running);
    ui.set_transaction_open(tab.in_transaction);
    ui.set_can_refresh_rows(tab.browse.is_some());
}

fn refresh_result(app: &App, ui: &Main) {
    let tab = &app.tabs[app.active];
    ui.set_status_left(tab.status_left.clone());
    ui.set_status_right(tab.status_right.clone());
    ui.set_readonly_note(SharedString::default());
    ui.set_pending_count(0);
    ui.set_editable(false);
    ui.set_grid_key(tab.grid().map_or(0, |g| g.serial()));
    match &tab.shown {
        Shown::Nothing => {
            ui.set_result_kind(0);
            ui.set_rows(model(Vec::new()));
        }
        Shown::Rows(g) => {
            let tr = ui.global::<Tr>();
            let returned = g.data.rows.len() as i32;
            ui.set_result_count(if g.data.truncated {
                tr.invoke_cut(returned)
            } else {
                tr.invoke_rows(returned)
            });
            ui.set_result_kind(1);
            ui.set_columns(g.data.grid_columns());
            ui.set_rows(ModelRc::from(g.clone()));
            ui.set_grid_width(g.data.content_width());
            ui.set_editable(g.editable());
            ui.set_pending_count(g.pending() as i32);
            if !g.editable() {
                ui.set_readonly_note(if let Some(t) = &g.data.table {
                    if t.no_transaction {
                        tr.invoke_no_transaction()
                    } else if t.key_hidden {
                        tr.invoke_key_hidden()
                    } else if t.untyped_key {
                        tr.invoke_untyped_key()
                    } else if t.unsafe_key {
                        tr.invoke_unsafe_key()
                    } else {
                        tr.invoke_no_key()
                    }
                } else {
                    tr.invoke_query_readonly()
                });
            }
        }
        Shown::Message(m) => {
            ui.set_result_kind(2);
            ui.set_message(m.into());
        }
        Shown::Error(e) => {
            ui.set_result_kind(3);
            ui.set_error(e.message.as_str().into());
        }
    }
    refresh_result_context(app, ui);
}

fn error_range(tab: &QueryTab, index: usize) -> Option<std::ops::Range<usize>> {
    let (revision, ranges) = tab.result_job.as_ref()?.origin.as_ref()?;
    if *revision != tab.editor.buf.revision() {
        return None;
    }
    ranges.get(index).cloned()
}

fn refresh_result_context(app: &App, ui: &Main) {
    let tab = &app.tabs[app.active];
    let tr = ui.global::<Tr>();
    let job = tab.result_job.as_ref();
    let statement_count = job.map_or(0, |job| job.statements.len());
    let failed = match &tab.shown {
        Shown::Error(error) => error.statement.filter(|&index| index < statement_count),
        _ => None,
    };
    ui.set_error_heading(match failed {
        Some(index) if statement_count > 1 => tr.invoke_statement_failed(index as i32 + 1, statement_count as i32),
        _ => tr.invoke_query_failed(),
    });
    ui.set_can_open_failed_sql(failed.is_some());
    ui.set_can_go_to_error(failed.is_some_and(|index| error_range(tab, index).is_some()));
    ui.set_can_show_executed_sql(tab.result_statement.is_some_and(|index| index < statement_count));
    ui.set_result_source(
        job.and_then(|job| job.browse.as_ref())
            .map_or_else(SharedString::default, |(database, table)| {
                tr.invoke_apply_target(database.as_str().into(), table.as_str().into())
            }),
    );
    ui.set_result_sql_changed(job.is_some_and(|job| {
        if let Some((revision, _)) = &job.origin {
            *revision != tab.editor.buf.revision()
        } else {
            job.browse.is_some() && job.statements.first().is_some_and(|sql| sql != tab.editor.buf.text())
        }
    }));
}

fn inspect_result_sql(app: &mut App, ui: &Main, failed: bool) {
    commit_typing(app, ui);
    let tab = app.tab();
    let index = if failed {
        match &tab.shown {
            Shown::Error(error) => error.statement,
            _ => None,
        }
    } else {
        tab.result_statement
    };
    let Some(index) = index else { return };
    if failed && let Some(range) = error_range(tab, index) {
        tab.editor.buf.set_cursor(range.end, false);
        tab.editor.buf.set_cursor(range.start, true);
        refresh_editor(app, ui);
        ui.invoke_reveal();
        ui.invoke_focus_editor();
        return;
    }
    if let Some(sql) = tab.result_job.as_ref().and_then(|job| job.statements.get(index)) {
        ui.set_sql_preview_text(sql.as_str().into());
        let lines: usize = sql.lines().map(|line| line.chars().count().div_ceil(85).max(1)).sum();
        ui.set_sql_preview_lines(lines.min(20) as i32);
        ui.set_sql_preview_failed(failed);
        ui.set_sql_preview_open(true);
    }
}

fn refresh(app: &mut App, ui: &Main) {
    refresh_tabs(app, ui);
    refresh_toolbar(app, ui);
    refresh_result(app, ui);
    refresh_tree(app, ui);
    refresh_editor(app, ui);
}

/// After the person changed the text or moved the caret: show it, and scroll to the caret. The suggestions close,
/// because their ranges are positions in the old text; typing asks for them again after this.
fn edited(app: &mut App, ui: &Main) {
    app.close_completion();
    refresh_editor(app, ui);
    ui.invoke_reveal();
}

fn commit_typing(app: &mut App, ui: &Main) {
    if app.commit_typing() {
        if let Some(g) = grid_of(app) {
            ui.set_grid_key(g.serial());
        }
        // The cell editor is about to go: the keyboard must not go with it.
        ui.invoke_focus_editor();
        edits_changed(app, ui);
    }
}

/// Called before the window moves to another tab: keeps the scroll position and what is in the cell editor.
fn remember_scroll(app: &mut App, ui: &Main) {
    commit_typing(app, ui);
    let y = ui.get_scroll();
    if let Some(t) = app.tabs.get_mut(app.active) {
        t.scroll = y;
    }
}

/// Shows the tab that was just chosen, scrolled where it was left.
fn arrive(app: &mut App, ui: &Main) {
    // The find bar belongs to the text it was opened on. Its box may have the keyboard, which must not go with it.
    if ui.get_find_open() {
        ui.set_find_open(false);
        ui.invoke_focus_editor();
    }
    // So do the suggestions: their ranges are positions in that text.
    app.close_completion();
    refresh(app, ui);
    let y = app.tab().scroll;
    ui.invoke_scroll_to(y);
}

fn activate(app: &mut App, ui: &Main, index: usize) {
    if index >= app.tabs.len() {
        return;
    }
    remember_scroll(app, ui);
    app.active = index;
    arrive(app, ui);
}

fn tab_clicked(app: &mut App, ui: &Main, visible_index: i32) {
    let Some(&index) = app.visible().get(visible_index as usize) else {
        return;
    };
    let id = app.tabs[index].id;
    if tab_click_is_double(&mut app.last_tab_click, id, Instant::now()) {
        rename_tab(app, ui, visible_index);
    } else {
        activate(app, ui, index);
    }
}

fn tab_click_is_double(last: &mut Option<(Instant, u64)>, id: u64, now: Instant) -> bool {
    match last.take() {
        Some((at, previous)) if previous == id && now.duration_since(at) < MULTI_CLICK => true,
        _ => {
            *last = Some((now, id));
            false
        }
    }
}

// ----- tabs -----

fn new_tab(app: &mut App, ui: &Main) {
    remember_scroll(app, ui);
    // A new tab runs where the picked tree row is, else on the connection the sidebar shows, else where the open tab does.
    let (conn, db) = match (app.selected, app.side.clone()) {
        (Some(Node::Db(_, di)) | Some(Node::Table(_, di, _)), Some(id)) => {
            let db = app
                .nodes
                .get(&id)
                .and_then(|n| n.dbs.get(di))
                .map_or_else(|| app.default_db(&id), |d| d.name.clone());
            (Some(id), db)
        }
        (_, Some(id)) => {
            let db = app.default_db(&id);
            (Some(id), db)
        }
        _ => (app.tabs[app.active].conn.clone(), app.tabs[app.active].db.clone()),
    };
    app.add_tab(conn.clone(), db, "", None);
    if let Some(id) = conn {
        ensure_databases(app, ui, &id);
    }
    arrive(app, ui);
    ui.invoke_scroll_to(0.0);
}

fn close_tab(app: &mut App, ui: &Main, index: usize) {
    // Not only the typing: closing another tab redraws this one, which must stay scrolled where it is.
    remember_scroll(app, ui);
    let Some(tab) = app.tabs.get(index) else { return };
    let unsaved = tab.pending() > 0 || tab.in_transaction;
    if unsaved || !tab.editor.buf.text().trim().is_empty() {
        let tr = ui.global::<Tr>();
        let body = if unsaved {
            tr.invoke_close_body()
        } else {
            tr.invoke_close_text_body()
        };
        ask(
            app,
            ui,
            Confirm::CloseTab(tab.id),
            ui.global::<Tr>().invoke_close_title(),
            body,
            ui.global::<Tr>().invoke_close_label(),
        );
        return;
    }
    remove_tab(app, ui, index);
}

fn remove_tab(app: &mut App, ui: &Main, index: usize) {
    let tab = app.tabs.remove(index);
    if let Some(conn) = tab
        .conn
        .clone()
        .filter(|_| !tab.editor.buf.text().trim().is_empty() || tab.title.is_some())
    {
        app.remember_closed(conn, &tab);
    }
    // Dropping the session closes its thread and connection; a query still running is interrupted first.
    if let (true, Some(s)) = (tab.running, &tab.session) {
        s.stop();
    }
    if app.active > index {
        app.active -= 1;
    } else if app.active == index {
        // The neighbour on the left in this connection, else the first one; a connection always keeps a tab.
        let shown = app.visible();
        match shown.iter().rfind(|&&i| i < index).or(shown.first()) {
            Some(&i) => app.active = i,
            None => {
                app.add_tab(tab.conn.clone(), tab.db.clone(), "", None);
            }
        }
    }
    arrive(app, ui);
    app.save_settings();
}

/// Ctrl+Shift+T: brings back the newest tab closed this run, if its connection still exists.
fn reopen_tab(app: &mut App, ui: &Main) {
    while let Some(t) = app.closed.pop() {
        if app.conn_index(&t.conn).is_none() {
            continue;
        }
        restore_closed_tab(app, ui, t);
        return;
    }
    refresh_tabs(app, ui);
}

fn reopen_closed_tab(app: &mut App, ui: &Main, closed_index: i32) {
    let Some(index) = closed_history_index(app.closed.len(), closed_index) else {
        return;
    };
    let tab = app.closed.remove(index);
    if app.conn_index(&tab.conn).is_some() {
        restore_closed_tab(app, ui, tab);
    } else {
        refresh_tabs(app, ui);
    }
}

fn closed_history_index(len: usize, index: i32) -> Option<usize> {
    usize::try_from(index).ok().filter(|&index| index < len)
}

fn restore_closed_tab(app: &mut App, ui: &Main, tab: SavedTab) {
    remember_scroll(app, ui);
    app.side = Some(tab.conn.clone());
    app.add_tab(Some(tab.conn.clone()), tab.db, &tab.text, tab.title);
    ensure_databases(app, ui, &tab.conn);
    arrive(app, ui);
    ui.invoke_scroll_to(0.0);
}

fn switch_relative(app: &mut App, ui: &Main, back: bool) {
    let shown = app.visible();
    let n = shown.len();
    let at = shown.iter().position(|&i| i == app.active).unwrap_or(0);
    activate(app, ui, shown[if back { (at + n - 1) % n } else { (at + 1) % n }]);
}

// ----- find and replace -----

/// Ctrl+F, or Ctrl+H with `replacing`. An open bar keeps what was typed and gets the keyboard back.
fn open_find(app: &mut App, ui: &Main, replacing: bool) {
    app.close_completion();
    ui.set_find_replacing(replacing);
    if ui.get_find_open() {
        ui.set_find_focus(ui.get_find_focus() + 1);
        refresh_editor(app, ui);
        return;
    }
    let buf = &app.tab().editor.buf;
    app.find = buf
        .selection()
        .map(|r| &buf.text()[r])
        .filter(|s| !s.contains('\n'))
        .unwrap_or_default()
        .to_string();
    ui.set_find_seed(app.find.as_str().into());
    ui.set_find_open(true);
    find_step(app, ui, true, true);
}

fn close_find(app: &mut App, ui: &Main) {
    ui.set_find_open(false);
    refresh_editor(app, ui);
    ui.invoke_focus_editor();
}

fn find_counts(app: &App, ui: &Main, (index, total): (usize, usize)) {
    ui.set_find_missing(total == 0 && !app.find.is_empty());
    ui.set_find_index(index as i32);
    ui.set_find_total(total as i32);
}

/// Selects the next match of the find bar's text and scrolls to it. `stay` keeps a match already selected (typing).
fn find_step(app: &mut App, ui: &Main, forward: bool, stay: bool) {
    let query = app.find.clone();
    let found = app.tab().editor.find(&query, forward, stay);
    find_counts(app, ui, found);
    edited(app, ui);
}

fn replace_one(app: &mut App, ui: &Main, with: &str) {
    let query = app.find.clone();
    let found = app.tab().editor.replace(&query, with);
    find_counts(app, ui, found);
    edited(app, ui);
}

fn replace_all(app: &mut App, ui: &Main, with: &str) {
    let query = app.find.clone();
    // Counted first: `replace_every` does not say how many it replaced.
    let count = app.tab().editor.find(&query, true, true).1;
    app.tab().editor.replace_every(&query, with);
    app.tab().status_left = ui.global::<Tr>().invoke_replaced(count as i32);
    // The counter would otherwise keep the numbers from before.
    find_counts(app, ui, (0, 0));
    ui.set_find_missing(false);
    refresh_result(app, ui);
    edited(app, ui);
}

/// Format SQL: like Run, the selection, else the statement under the caret. Typing over it is one undo step.
fn format_sql(app: &mut App, ui: &Main) {
    let esc = app
        .tab()
        .conn
        .clone()
        .and_then(|id| app.cfg(&id).map(|c| c.kind.backslash_escapes()))
        .unwrap_or(true);
    let indent = app.settings.indent;
    let ed = &mut app.tab().editor;
    let text = ed.buf.text().to_string();
    let range = ed.buf.selection().or_else(|| sql::at(&text, ed.buf.cursor(), esc));
    let Some(range) = range else { return };
    let part = text[range.clone()].trim();
    if part.is_empty() {
        return;
    }
    let Some(formatted) = sql::format(part, indent, esc) else {
        app.tab().status_left = ui.global::<Tr>().invoke_not_formatted();
        refresh_result(app, ui);
        return;
    };
    // Select only the trimmed statement, so the whitespace around it stays.
    let start = range.start + text[range.clone()].find(part).unwrap_or(0);
    ed.buf.select(start..start + part.len());
    ed.insert(&formatted);
    edited(app, ui);
}

fn ask(app: &mut App, ui: &Main, what: Confirm, title: SharedString, body: SharedString, label: SharedString) {
    // A message only has an OK; a question that loses something has a red button next to Cancel.
    ui.set_confirm_info(matches!(what, Confirm::Info));
    ui.set_confirm_close_default(matches!(&what, Confirm::CloseTab(_)));
    app.confirm = Some(what);
    ui.set_confirm_title(title);
    ui.set_confirm_body(body);
    ui.set_confirm_label(label);
    ui.set_confirm_open(true);
}

// ----- editing the result -----

fn grid_of(app: &mut App) -> Option<Rc<GridModel>> {
    app.tab().grid().cloned()
}

/// After an edit the row has changed in the model; the status bar and the tab marker follow.
fn edits_changed(app: &mut App, ui: &Main) {
    refresh_tabs(app, ui);
    if let Some(g) = grid_of(app) {
        ui.set_pending_count(g.pending() as i32);
    }
}

pub(crate) struct PreparedApply {
    stmts: Vec<db::Stmt>,
    preview: String,
    inserts: i32,
    updates: i32,
    deletes: i32,
}

fn apply_request(app: &mut App, ui: &Main) {
    commit_typing(app, ui);
    let Some(g) = app.editable_grid() else { return };
    let Some(table) = &g.data.table else { return };
    if g.pending() == 0 {
        return;
    }
    ui.set_apply_count(g.pending() as i32);
    let tr = ui.global::<Tr>();
    ui.set_apply_target(tr.invoke_apply_target(
        g.data.kind.quote(&table.db).into(),
        g.data.kind.quote(&table.table).into(),
    ));
    ui.set_apply_inserts(0);
    ui.set_apply_updates(0);
    ui.set_apply_deletes(0);
    ui.set_apply_sql(tr.invoke_preparing_apply());
    ui.set_apply_ready(false);
    app.to_apply = None;
    app.apply_generation += 1;
    let generation = app.apply_generation;
    let tab = app.tab().id;
    let grid = g.serial();
    let kind = g.data.kind;
    let table = table.clone();
    let snapshot = g.edit_snapshot();
    let prepare = move || {
        let list = snapshot();
        let stmts = edits::build(kind, &table, &list)?;
        let (mut inserts, mut updates, mut deletes) = (0, 0, 0);
        for edit in list {
            match edit {
                edits::RowEdit::Insert(_) => inserts += 1,
                edits::RowEdit::Update { .. } => updates += 1,
                edits::RowEdit::Delete { .. } => deletes += 1,
            }
        }
        let mut preview = String::new();
        for stmt in &stmts {
            let line = edits::preview(kind, stmt);
            if preview.len() + line.len() > 64_000 {
                preview.push('…');
                break;
            }
            preview.push_str(&line);
            preview.push_str(";\n");
        }
        Ok(PreparedApply {
            stmts,
            preview,
            inserts,
            updates,
            deletes,
        })
    };
    ui.set_apply_open(true);
    if app.fixture {
        apply_prepared(app, ui, generation, tab, grid, prepare());
    } else {
        let weak = app.weak.clone();
        std::thread::spawn(move || {
            worker::push(
                &weak,
                Event::ApplyPrepared {
                    generation,
                    tab,
                    grid,
                    result: prepare(),
                },
            );
        });
    }
}

fn apply_prepared(
    app: &mut App,
    ui: &Main,
    generation: u64,
    tab: u64,
    grid: i32,
    result: Result<PreparedApply, String>,
) {
    if generation != app.apply_generation || !ui.get_apply_open() {
        return;
    }
    let current = app.tab();
    if current.id != tab || current.grid().is_none_or(|g| g.serial() != grid) {
        ui.set_apply_open(false);
        return;
    }
    match result {
        Ok(prepared) => {
            ui.set_apply_sql(prepared.preview.into());
            ui.set_apply_inserts(prepared.inserts);
            ui.set_apply_updates(prepared.updates);
            ui.set_apply_deletes(prepared.deletes);
            app.to_apply = Some((tab, grid, prepared.stmts));
            ui.set_apply_ready(true);
        }
        Err(why) => {
            ui.set_apply_open(false);
            let tr = ui.global::<Tr>();
            ask(
                app,
                ui,
                Confirm::Info,
                tr.invoke_apply_failed_title(),
                why.into(),
                tr.invoke_ok(),
            );
        }
    }
}

fn discard_request(app: &mut App, ui: &Main) {
    commit_typing(app, ui);
    let Some(grid) = app.editable_grid() else { return };
    let count = grid.pending() as i32;
    if count == 0 {
        return;
    }
    let tr = ui.global::<Tr>();
    let tab = app.tabs[app.active].id;
    ask(
        app,
        ui,
        Confirm::DiscardChanges {
            tab,
            grid: grid.serial(),
        },
        tr.invoke_discard_title(count),
        tr.invoke_discard_body(),
        tr.invoke_discard_label(),
    );
}

fn apply_confirm(app: &mut App, ui: &Main) {
    let Some((tab_id, grid, stmts)) = app.to_apply.take() else {
        return;
    };
    let tab = app.tab();
    if tab.running || tab.id != tab_id {
        return;
    }
    let Some(table) = tab
        .grid()
        .filter(|g| g.serial() == grid)
        .and_then(|g| g.data.table.as_ref())
    else {
        return;
    };
    let (database, table) = (table.db.clone(), table.table.clone());
    let Some(session) = &tab.session else {
        // Saving the connection dropped the session; the edits may belong to another server now.
        let tr = ui.global::<Tr>();
        let body = tr.invoke_connection_changed();
        ask(
            app,
            ui,
            Confirm::Info,
            tr.invoke_apply_failed_title(),
            body,
            tr.invoke_ok(),
        );
        return;
    };
    let id = tab.id;
    tab.run += 1;
    let run = tab.run;
    tab.running = true;
    let stop = session.stop_requested.clone();
    stop.store(false, std::sync::atomic::Ordering::SeqCst);
    session.submit_apply(move |d| Event::Applied {
        tab: id,
        run,
        result: d
            .map_err(str::to_string)
            .and_then(|d| d.apply(&stmts, &stop, (&database, &table))),
    });
    refresh_tabs(app, ui);
    ui.set_running(true);
}

fn applied(app: &mut App, ui: &Main, tab_id: u64, run: u64, result: Result<u64, String>) {
    let tr = ui.global::<Tr>();
    let Some(tab) = app.tab_by_id(tab_id) else { return };
    if tab.run != run {
        return;
    }
    tab.running = false;
    match result {
        Ok(n) => {
            tab.status_left = tr.invoke_applied(n as i32);
            if let Some(g) = tab.grid() {
                g.discard();
            }
            // The rows are read again, so the grid shows what the server now holds (new keys, defaults).
            if let Some((index, job)) = app.reload_job(tab_id) {
                submit(app, ui, index, job);
            }
        }
        // Stopped: nothing was written, and the edits are still there.
        Err(e) if e.is_empty() => tab.status_left = tr.invoke_stopped(),
        Err(e) => {
            if matches!(
                e.as_str(),
                db::LOST | db::STALE_RESULT | db::EDIT_TARGET_CHANGED | db::APPLY_UNKNOWN | db::APPLY_PARTIAL_ROLLBACK
            ) {
                tab.in_transaction = false;
                tab.session = None;
            }
            // Keep the staged edits visible for review, including when the commit outcome is unknown.
            let why: SharedString = match e.as_str() {
                db::NOT_FOUND => tr.invoke_row_gone(),
                db::IN_TRANSACTION => tr.invoke_in_transaction(),
                db::LOST => tr.invoke_lost(),
                db::STALE_RESULT => tr.invoke_connection_changed(),
                db::EDIT_TARGET_CHANGED => tr.invoke_edit_target_changed(),
                db::APPLY_UNKNOWN => tr.invoke_apply_unknown(),
                db::APPLY_PARTIAL_ROLLBACK => tr.invoke_apply_partial_rollback(),
                _ => e.into(),
            };
            ask(
                app,
                ui,
                Confirm::Info,
                tr.invoke_apply_failed_title(),
                why,
                tr.invoke_ok(),
            );
        }
    }
    refresh_tabs(app, ui);
    refresh_toolbar(app, ui);
    refresh_result(app, ui);
}

fn export_csv(app: &mut App, ui: &Main) {
    commit_typing(app, ui);
    let Some(g) = grid_of(app) else {
        app.tab().status_left = ui.global::<Tr>().invoke_nothing_to_export();
        refresh_result(app, ui);
        return;
    };
    let save = g.csv_snapshot();
    let (weak, cut, tab) = (app.weak.clone(), g.data.truncated, app.tab().id);
    std::thread::spawn(move || {
        let Some(path) = rfd::FileDialog::new()
            .set_file_name("result.csv")
            .add_filter("CSV", &["csv"])
            .save_file()
        else {
            return;
        };
        let result = save(&path)
            .map(|()| (path.to_string_lossy().into_owned(), cut))
            .map_err(|e| e.to_string());
        worker::push(&weak, Event::Exported { tab, result });
    });
}

// ----- events from the worker threads -----

fn handle_event(app: &mut App, ui: &Main, event: Event) {
    let tr = ui.global::<Tr>();
    match event {
        Event::Databases { conn, run, result } => {
            let Some(ci) = app.conn_index(&conn) else { return };
            let Some(node) = app.nodes.get_mut(&conn).filter(|n| n.run == run) else {
                return;
            };
            node.loading = false;
            let mut single = false;
            match result {
                Ok(names) => {
                    node.dbs = names
                        .into_iter()
                        .map(|name| DbNode {
                            name,
                            ..Default::default()
                        })
                        .collect();
                    // A single database (SQLite) is opened for the person: there is nothing to choose.
                    if node.dbs.len() == 1 {
                        node.dbs[0].expanded = true;
                        single = true;
                    }
                }
                Err(e) => {
                    node.error = Some(e);
                    // A failed connection is dropped, so Refresh (or the next try) connects again.
                    node.session = None;
                }
            }
            if single {
                load_tables(app, ui, ci, 0);
            }
            if app.side.as_deref() == Some(&conn) {
                tree::load_filter_tables(app);
            }
            // A tab that was waiting for the list gets its database now.
            let db = app.default_db(&conn);
            for t in app
                .tabs
                .iter_mut()
                .filter(|t| t.conn.as_ref() == Some(&conn) && t.db.is_empty())
            {
                t.db = db.clone();
            }
            refresh_tree(app, ui);
            refresh_toolbar(app, ui);
        }
        Event::Tables { conn, run, db, result } => {
            let Some(d) = app
                .nodes
                .get_mut(&conn)
                .filter(|n| n.run == run)
                .and_then(|n| n.dbs.iter_mut().find(|d| d.name == db))
            else {
                return;
            };
            d.loading = false;
            d.loaded = true;
            match result {
                Ok(t) => d.tables = t,
                Err(e) => d.error = Some(e),
            }
            if app.side.as_deref() == Some(conn.as_str()) {
                tree::load_filter_tables(app);
            }
            refresh_tree(app, ui);
        }
        Event::CompletionSchema {
            conn,
            db,
            generation,
            requested,
            result,
        } => {
            let Some(node) = app.nodes.get_mut(&conn) else { return };
            let Some(schema) = node.dbs.iter_mut().find(|d| d.name == db) else {
                return;
            };
            if schema.schema_generation != generation {
                return;
            }
            schema.schema_loading = false;
            let succeeded = if let Ok((tables, fields)) = result {
                if let Some(tables) = tables {
                    schema.tables = tables;
                    schema.schema_loaded = true;
                }
                schema.schema.extend(fields);
                schema.schema_columns_loaded.extend(requested);
                true
            } else {
                false
            };
            // The tree's rows are indexes into `tables`: a shorter or reordered list must redraw them.
            refresh_tree(app, ui);
            let manual = app.completion_open && app.completion.is_empty();
            let wanted = !app.completion_dismissed;
            if succeeded && wanted && app.tab().conn.as_deref() == Some(conn.as_str()) && app.tab().db == db {
                update_completion(app, ui, !manual);
            } else if !succeeded {
                refresh_editor(app, ui);
            }
        }
        Event::Ran {
            tab,
            run,
            result,
            in_transaction,
            database,
        } => ran(app, ui, tab, run, result, in_transaction, database),
        Event::ApplyPrepared {
            generation,
            tab,
            grid,
            result,
        } => apply_prepared(app, ui, generation, tab, grid, result),
        Event::Applied { tab, run, result } => applied(app, ui, tab, run, result),
        Event::Tested { run, result } => {
            connections::invalidate_connection_test(app, ui);
            if run != app.test_run || app.tested_form.is_none() {
                return;
            }
            ui.set_c_testing(false);
            ui.set_c_test_ok(result.is_ok());
            ui.set_c_test_message(result.err().map_or_else(|| tr.invoke_connected(), SharedString::from));
        }
        Event::SecretFailed(why) => ask(
            app,
            ui,
            Confirm::Info,
            tr.invoke_secret_title(),
            why.into(),
            tr.invoke_ok(),
        ),
        Event::PickedFile { request, path }
            if request == app.file_pick
                && ui.get_connect_open()
                && Kind::ALL.get(ui.get_c_kind() as usize) == Some(&Kind::Sqlite) =>
        {
            ui.set_c_path(path.into());
        }
        Event::PickedFile { .. } => {}
        // On the tab that was exported, which may not be the one on screen by now.
        Event::Exported { tab, result } => {
            let text = match result {
                Ok((path, false)) => tr.invoke_saved_csv(path.into()),
                Ok((path, true)) => tr.invoke_saved_csv_cut(path.into()),
                Err(e) => tr.invoke_csv_failed(e.into()),
            };
            if let Some(tab) = app.tab_by_id(tab) {
                tab.status_left = text;
                refresh_result(app, ui);
            }
        }
    }
}

// ----- keys -----

/// The desktop's monospace font. Slint takes one family name, not the generic `monospace`, so ask fontconfig.
fn monospace_family() -> String {
    std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", "monospace"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| "DejaVu Sans Mono".into())
}

/// Registers a Slint callback whose body gets the app state and the window. The state is borrowed for the call only.
macro_rules! on {
    ($ui:ident, $app:ident, $register:ident, |$a:ident, $u:ident $(, $arg:ident)*| $body:expr) => {{
        let (weak, app) = ($ui.as_weak(), $app.clone());
        $ui.$register(move |$($arg),*| {
            let $u = weak.unwrap();
            let mut $a = app.borrow_mut();
            $body
        });
    }};
}

/// One `org.gnome.desktop.interface` value from the desktop's settings portal, as gdbus prints it (`(<<'Yaru'>>,)`).
/// Ported from FastApiClient, where the Flatpak showed a plain arrow instead of the resize cursor.
fn portal_setting(key: &str) -> Option<String> {
    let out = std::process::Command::new("gdbus")
        .args(["call", "--session", "--dest", "org.freedesktop.portal.Desktop"])
        .args(["--object-path", "/org/freedesktop/portal/desktop"])
        .args([
            "--method",
            "org.freedesktop.portal.Settings.Read",
            "org.gnome.desktop.interface",
            key,
        ])
        .output()
        .ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    let v = match text.split('\'').nth(1) {
        Some(s) => s.to_string(),
        None => text.chars().filter(char::is_ascii_digit).collect(),
    };
    (out.status.success() && !v.is_empty() && v.len() < 64 && !v.contains('/')).then_some(v)
}

/// In the Flatpak the host's `icons/default` is a symlink into /etc, which the sandbox cannot follow, so the cursor
/// loader finds no theme and shows a plain arrow everywhere (the sidebar's resize cursor, the text cursor). Name the
/// user's theme explicitly; the host icon directories are shared and on `XCURSOR_PATH` by the manifest.
fn flatpak_cursor_theme() {
    if std::env::var_os("FLATPAK_ID").is_none() || std::env::var_os("XCURSOR_THEME").is_some() {
        return;
    }
    // SAFETY: runs first in main, before any thread exists.
    unsafe {
        if let Some(theme) = portal_setting("cursor-theme") {
            std::env::set_var("XCURSOR_THEME", theme);
        }
        if std::env::var_os("XCURSOR_SIZE").is_none()
            && let Some(size) = portal_setting("cursor-size")
        {
            std::env::set_var("XCURSOR_SIZE", size);
        }
    }
}

fn main() {
    if std::env::args().skip(1).any(|a| a == "-V" || a == "--version") {
        return println!("fastdb {}", env!("CARGO_PKG_VERSION"));
    }
    flatpak_cursor_theme();
    // Fixtures (scripts/ui-snapshot.sh) never touch a real running instance. Debug builds only, like the fixtures.
    #[cfg(debug_assertions)]
    let fixture_mode = fixtures::mode();
    #[cfg(not(debug_assertions))]
    let fixture_mode: Option<usize> = None;
    let fixture_run = fixture_mode.is_some();
    // One window: a copy is already open, so it comes to the front and this one leaves before setting anything up.
    if !fixture_run && instance::send("show") {
        return;
    }
    // Forced so the 100 MB GL renderer is never pulled in by accident.
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .expect("cannot start the Slint software renderer");
    // The desktop finds the icon and name by this id: the .desktop file's name (Devel builds rename both). After the
    // backend is selected and before the window exists. It only fails without a platform, and then nothing runs.
    let _ = slint::set_xdg_app_id(std::env::var("FLATPAK_ID").unwrap_or_else(|_| "io.github.evandro777.FastDB".into()));

    let (settings, load_error) = match Settings::load() {
        Ok(settings) => (settings, None),
        Err(e) => (Settings::default(), Some(e.to_string())),
    };
    let ui = Main::new().unwrap();
    // Take the socket now that the window exists; a later start sends "show" and this window is raised.
    if !fixture_run {
        let weak = ui.as_weak();
        let raise = move |_command: String| {
            let _ = weak.upgrade_in_event_loop(|ui| instance::raise(ui.window()));
        };
        if instance::claim("show", raise) {
            return;
        }
    }
    select_language(&language(&settings));
    ui.set_language_index(LANGUAGES.iter().position(|l| *l == settings.language).unwrap_or(0) as i32);
    ui.set_color_scheme_index(theme_index(&settings.theme));
    ui.set_indent_index(INDENTS.iter().position(|n| *n == settings.indent).unwrap_or(1) as i32);
    ui.set_font_family(monospace_family().into());
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_sidebar_width(settings.sidebar_width);
    let (width, height, maximized) = (settings.width, settings.height, settings.maximized);
    let pos = settings.x.zip(settings.y);

    let app = Rc::new(RefCell::new(App::new(settings, ui.as_weak(), fixture_run)));
    if let Some(error) = load_error {
        let message = ui.global::<Tr>().invoke_settings_backup_failed(error.into());
        ui.set_settings_save_error(message.clone());
        app.borrow_mut().settings_load_error = Some(message);
    }
    ui.set_tree(app.borrow().tree_model.clone().into());
    #[cfg(debug_assertions)]
    if let Some(mode) = fixture_mode {
        fixtures::apply(&mut app.borrow_mut(), &ui, mode);
    }
    {
        let mut a = app.borrow_mut();
        // A tab with a connection but no list of databases yet: ask for it.
        if let (false, Some(id)) = (fixture_run, a.tabs[a.active].conn.clone()) {
            ensure_databases(&mut a, &ui, &id);
        }
        // The connection the sidebar opens on.
        if let (false, Some(id)) = (fixture_run, a.side.clone()) {
            ensure_databases(&mut a, &ui, &id);
        }
        refresh(&mut a, &ui);
    }

    // Grammars load on a thread (a few tens of ms); the text is plain until they are ready.
    {
        let weak = ui.as_weak();
        highlight::load_in_background(move || {
            let _ = weak.upgrade_in_event_loop(|ui| ui.invoke_grammars_ready());
        });
    }
    on!(ui, app, on_grammars_ready, |a, ui| {
        for t in &mut a.tabs {
            t.editor.grammars_loaded();
        }
        refresh_editor(&mut a, &ui);
    });
    on!(ui, app, on_thread_event, |a, ui| loop {
        let next = EVENTS.lock().unwrap_or_else(|e| e.into_inner()).pop_front();
        let Some(event) = next else { break };
        handle_event(&mut a, &ui, event);
    });

    // Tabs and where they run.
    on!(ui, app, on_new_tab, |a, ui| new_tab(&mut a, &ui));
    // The strip lists only the shown connection's tabs, so its index is a position among them.
    on!(ui, app, on_switch_tab, |a, ui, i| {
        tab_clicked(&mut a, &ui, i);
    });
    on!(ui, app, on_close_tab, |a, ui, i| {
        if let Some(&t) = a.visible().get(i as usize) {
            close_tab(&mut a, &ui, t);
        }
    });
    on!(ui, app, on_rename_tab, |a, ui, i| rename_tab(&mut a, &ui, i));
    on!(ui, app, on_rename_save, |a, ui, name| rename_saved(&mut a, &ui, &name));
    on!(ui, app, on_rename_dismissed, |a, _ui| a.renaming = None);
    on!(ui, app, on_reopen_closed_tab, |a, ui, i| reopen_closed_tab(
        &mut a, &ui, i
    ));
    on!(ui, app, on_db_changed, |a, ui, i| {
        if a.tab().running {
            refresh_toolbar(&a, &ui);
            return;
        }
        let name = a.tab().conn.clone().and_then(|id| {
            a.nodes
                .get(&id)
                .and_then(|n| n.dbs.get(i as usize))
                .map(|d| d.name.clone())
        });
        if let Some(name) = name {
            a.tab().db = name;
            refresh_toolbar(&a, &ui);
        }
    });
    on!(ui, app, on_run, |a, ui, all| run(&mut a, &ui, all));
    on!(ui, app, on_run_script, |a, ui| running::run_script(&mut a, &ui));
    on!(ui, app, on_inspect_result_sql, |a, ui, failed| inspect_result_sql(
        &mut a, &ui, failed
    ));
    on!(ui, app, on_revert_cell, |a, ui, row, col| {
        commit_typing(&mut a, &ui);
        if let Some(grid) = a.editable_grid() {
            grid.revert_cell(row as usize, col as usize);
            edits_changed(&mut a, &ui);
        }
    });
    on!(ui, app, on_restore_row, |a, ui, row| {
        commit_typing(&mut a, &ui);
        if let Some(grid) = a.editable_grid() {
            grid.restore_row(row as usize);
            edits_changed(&mut a, &ui);
        }
    });
    on!(ui, app, on_pick_open_tab, |a, ui, i| {
        if let Some(index) = a.visible().get(i as usize).copied() {
            activate(&mut a, &ui, index);
        }
    });
    on!(ui, app, on_stop, |a, ui| stop(&mut a, &ui));
    on!(ui, app, on_export_csv, |a, ui| export_csv(&mut a, &ui));
    on!(ui, app, on_refresh_rows, |a, ui| tree::refresh_rows(&mut a, &ui));
    on!(ui, app, on_resize_column, |a, ui, column, width| {
        if let Some(grid) = grid_of(&mut a) {
            grid.resize_column(column as usize, width);
            ui.set_grid_width(grid.data.content_width());
        }
    });
    on!(ui, app, on_fit_column, |a, ui, column| {
        if let Some(grid) = grid_of(&mut a) {
            grid.fit_column(column as usize);
            ui.set_grid_width(grid.data.content_width());
        }
    });

    // The tree.
    on!(ui, app, on_table_filter_edited, |a, ui, term| {
        a.table_filter = term.trim().to_lowercase();
        tree::load_filter_tables(&mut a);
        refresh_tree(&mut a, &ui);
    });
    on!(ui, app, on_tree_clicked, |a, ui, i| tree_clicked(
        &mut a, &ui, i as usize
    ));
    on!(ui, app, on_tree_opened, |a, ui, i| {
        if let Some(&Node::Table(ci, di, ti)) = a.rows.get(i as usize) {
            browse(&mut a, &ui, ci, di, ti);
        }
    });
    on!(ui, app, on_tree_action, |a, ui, i, action| tree_action(
        &mut a, &ui, i as usize, action
    ));
    on!(ui, app, on_side_changed, |a, ui, i| {
        let id = a.settings.connections.get(i as usize).map(|c| c.id.clone());
        show_connection(&mut a, &ui, id);
    });
    on!(ui, app, on_side_refresh, |a, ui| reload_connection(&mut a, &ui));

    // Manage menu: edit or delete the connection the sidebar shows, or add one.
    on!(ui, app, on_manage_add, |a, ui| {
        open_connection_dialog(&mut a, &ui, None);
    });
    on!(ui, app, on_manage_edit, |a, ui, i| {
        open_connection_dialog(&mut a, &ui, Some(i as usize));
    });
    on!(ui, app, on_manage_delete, |a, ui, i| {
        let Some(cfg) = a.settings.connections.get(i as usize) else {
            return;
        };
        let (id, name) = (cfg.id.clone(), cfg.name.clone());
        let tr = ui.global::<Tr>();
        ask(
            &mut a,
            &ui,
            Confirm::DeleteConnection(id),
            tr.invoke_delete_title(name.into()),
            tr.invoke_delete_body(),
            tr.invoke_delete_label(),
        );
    });

    // The grid.
    // A long or multi-line value is edited in a window: the one-line box would drop its line breaks.
    on!(ui, app, on_edit_start, |a, ui, r, c| {
        // While the tab runs no editor opens at all: a window opened now would save into the result that replaces this one.
        let Some(grid) = a.editable_grid() else { return true };
        let text = grid.cell(r as usize, c as usize).flatten().unwrap_or_default();
        if text.chars().count() <= BIG_CELL && !text.contains(['\r', '\n', '\t']) {
            return false;
        }
        let name = a.tab().grid().and_then(|g| g.data.columns.get(c as usize).cloned());
        ui.set_cell_title(name.unwrap_or_default().into());
        ui.set_cell_readonly(false);
        ui.set_cell_text(text.into());
        ui.set_cell_row(r);
        ui.set_cell_col(c);
        ui.set_cell_open(true);
        true
    });
    on!(ui, app, on_view_cell, |a, ui, r, c| {
        commit_typing(&mut a, &ui);
        let Some(grid) = grid_of(&mut a) else { return };
        let (row, col) = (r as usize, c as usize);
        let Some(name) = grid.data.columns.get(col) else { return };
        let Some(value) = grid.cell(row, col) else { return };
        let text = value.map_or_else(
            || {
                if grid.uses_default(row, col) {
                    ui.global::<Tr>().invoke_default_value()
                } else {
                    "NULL".into()
                }
            },
            SharedString::from,
        );
        ui.set_cell_title(name.into());
        ui.set_cell_text(text);
        ui.set_cell_readonly(true);
        ui.set_cell_open(true);
    });
    on!(ui, app, on_cell_edited, |a, ui, r, c, text| {
        if let Some(g) = a.editable_grid() {
            g.set_cell(r as usize, c as usize, Some(text.to_string()));
        }
        edits_changed(&mut a, &ui);
    });
    on!(ui, app, on_cell_typing, |a, _ui, r, c, text| {
        let id = a.tab().id;
        a.typing = Some((id, r as usize, c as usize, text.to_string()));
    });
    // The cell editor closed: what it held was either handed over by `cell-edited` or thrown away with Esc.
    on!(ui, app, on_cell_typing_done, |a, _ui| a.typing = None);
    on!(ui, app, on_set_null, |a, ui, r, c| {
        if let Some(g) = a.editable_grid() {
            g.set_cell(r as usize, c as usize, None);
        }
        edits_changed(&mut a, &ui);
    });
    on!(ui, app, on_delete_row, |a, ui, r| {
        // Deleting an added row moves the ones after it, so the typed value goes in first.
        commit_typing(&mut a, &ui);
        if let Some(g) = a.editable_grid() {
            g.delete_row(r as usize);
        }
        edits_changed(&mut a, &ui);
    });
    on!(ui, app, on_copy_cell, |a, ui, r, c| {
        if let Some(g) = grid_of(&mut a) {
            let text = g.cell(r as usize, c as usize).flatten().unwrap_or_default();
            // The note is only shown, not kept: the next copy brings the tab's own status back.
            if text.is_empty() {
                // Slint copies nothing then, so the clipboard still holds what was there: say so.
                ui.set_status_left(ui.global::<Tr>().invoke_nothing_to_copy());
            } else {
                ui.invoke_copy_text(text.into());
                ui.set_status_left(a.tab().status_left.clone());
            }
        }
    });
    on!(ui, app, on_add_row, |a, ui| {
        if let Some(g) = a.editable_grid() {
            let at = g.add_row();
            ui.set_reveal_row(at as i32);
            ui.set_reveal_seq(ui.get_reveal_seq() + 1);
        }
        edits_changed(&mut a, &ui);
    });
    on!(ui, app, on_discard, |a, ui| discard_request(&mut a, &ui));
    on!(ui, app, on_apply_request, |a, ui| apply_request(&mut a, &ui));
    on!(ui, app, on_apply_confirm, |a, ui| apply_confirm(&mut a, &ui));
    on!(ui, app, on_apply_dismissed, |a, _ui| a.to_apply = None);

    // The dialogs.
    on!(ui, app, on_connect_save, |a, ui| connect_save(&mut a, &ui));
    on!(ui, app, on_connect_test, |a, ui| connect_test(&mut a, &ui));
    on!(ui, app, on_connect_fields_changed, |a, ui| {
        connections::invalidate_connection_test(&mut a, &ui)
    });
    on!(ui, app, on_connect_choose_file, |a, _ui| connect_choose_file(&mut a));
    on!(ui, app, on_confirm_accepted, |a, ui| {
        match a.confirm.take() {
            Some(Confirm::DeleteConnection(id)) => delete_connection(&mut a, &ui, &id),
            Some(Confirm::CloseTab(id)) => {
                if let Some(i) = a.tabs.iter().position(|t| t.id == id) {
                    remove_tab(&mut a, &ui, i);
                }
            }
            Some(Confirm::DiscardChanges { tab, grid }) if a.tabs[a.active].id == tab => {
                if let Some(g) = a.editable_grid().filter(|g| g.serial() == grid) {
                    g.discard();
                    g.renumber();
                    ui.set_grid_key(g.serial());
                    edits_changed(&mut a, &ui);
                }
            }
            Some(Confirm::DiscardChanges { .. }) => {}
            Some(Confirm::RunWithoutWhere { tab, job }) => {
                if let Some(i) = a.tabs.iter().position(|t| t.id == tab) {
                    submit(&mut a, &ui, i, job);
                }
            }
            Some(Confirm::Quit) => {
                if a.can_quit(&ui) {
                    let _ = slint::quit_event_loop();
                }
            }
            Some(Confirm::QuitUnsaved) => {
                let _ = slint::quit_event_loop();
            }
            Some(Confirm::Info) | None => {}
        }
    });
    on!(ui, app, on_confirm_dismissed, |a, _ui| a.confirm = None);

    on!(ui, app, on_find_changed, |a, ui, query| {
        a.find = query.into();
        find_step(&mut a, &ui, true, true);
    });
    on!(ui, app, on_find_step, |a, ui, forward| find_step(
        &mut a, &ui, forward, false
    ));
    on!(ui, app, on_find_replace, |a, ui, with| replace_one(&mut a, &ui, &with));
    on!(ui, app, on_find_replace_all, |a, ui, with| replace_all(
        &mut a, &ui, &with
    ));
    on!(ui, app, on_find_dismiss, |a, ui| close_find(&mut a, &ui));

    // The parameters dialog.
    on!(ui, app, on_param_edited, |a, _ui, index, value| {
        let field = a.binding.as_mut().and_then(|b| b.2.get_mut(index.max(0) as usize));
        if let Some(field) = field {
            field.1 = value.into();
        }
    });
    on!(ui, app, on_params_run, |a, ui| run_bound(&mut a, &ui));
    on!(ui, app, on_params_dismissed, |a, _ui| a.binding = None);

    // The editor: Slint forwards keys, text and the mouse; Rust owns the text.
    // The suggestion list takes its own keys (arrows, Enter, Tab, Esc) before this is called.
    on!(ui, app, on_key, |a, ui, text, ctrl, shift, alt| {
        a.close_completion();
        let page_rows = ui.get_visible_rows().max(0) as usize;
        let mods = Mods { ctrl, shift, alt };
        // Anything else is text: let it through to the hidden input, which hands it back as `typed`.
        let KeyOutcome::Used { clipboard, .. } = handle_key(&mut a.tab().editor, &text, mods, page_rows) else {
            return false;
        };
        edited(&mut a, &ui);
        // Done once the state is no longer borrowed: both of these come back into Rust through `typed`.
        drop(a);
        match clipboard {
            Some(Clipboard::Copy(s)) => ui.invoke_copy_text(s.into()),
            Some(Clipboard::Paste) => ui.invoke_paste(),
            None => {}
        }
        true
    });
    on!(ui, app, on_typed, |a, ui, text| {
        a.tab().editor.insert(&text);
        edited(&mut a, &ui);
        update_completion(&mut a, &ui, true);
    });
    on!(ui, app, on_complete_pick, |a, ui, index| accept_completion(
        &mut a,
        &ui,
        index.max(0) as usize
    ));
    on!(ui, app, on_complete_dismiss, |a, ui| {
        a.close_completion();
        refresh_editor(&mut a, &ui);
    });
    on!(ui, app, on_format_sql, |a, ui| format_sql(&mut a, &ui));
    on!(ui, app, on_mouse, |a, ui, kind, row, col, shift, _ctrl| {
        // The pointer only moved (kind 3): nothing here follows it, and it must not close the suggestions.
        if kind == 3 {
            return;
        }
        a.close_completion();
        let (r, c) = (row.max(0) as usize, col.max(0) as usize);
        let clicks = match a.last_press {
            Some((at, lr, lc, n)) if kind == 0 && at.elapsed() < MULTI_CLICK && (lr, lc) == (row, col) && n < 3 => {
                n + 1
            }
            _ => 1,
        };
        match kind {
            0 => a.tab().editor.press(r, c, shift, clicks),
            1 if !a.alt_press => a.tab().editor.drag(r, c),
            // Alt+click: one more caret.
            4 => a.tab().editor.press_alt(r, c),
            _ => return,
        }
        match kind {
            0 => (a.alt_press, a.last_press) = (false, Some((Instant::now(), row, col, clicks))),
            4 => (a.alt_press, a.last_press) = (true, None),
            _ => {}
        }
        edited(&mut a, &ui);
    });
    // The width, the scroll position or the font changed. Only a new width needs the text wrapped again.
    let relayout = {
        let (weak, app) = (ui.as_weak(), app.clone());
        move || {
            // A change that arrives while an event is being handled is picked up by the next one.
            let Ok(mut a) = app.try_borrow_mut() else { return };
            let ui = weak.unwrap();
            a.cols = ui.get_cols().max(1) as usize;
            refresh_editor(&mut a, &ui);
        }
    };
    ui.on_layout_changed(relayout.clone());
    // The first layout happens after this function sets things up, and a value that never changes has no change event.
    slint::Timer::single_shot(Duration::from_millis(20), relayout);

    // The shortcuts of the whole window.
    on!(ui, app, on_app_key, |a, ui, text, ctrl, shift, alt| {
        if alt {
            return false;
        }
        if !ctrl {
            // A request still waiting for the schema is dropped too, but only a list on screen uses up the Esc.
            if text == char::from(SlintKey::Escape).to_string() && a.completion_open {
                let shown = !a.completion.is_empty();
                a.close_completion();
                refresh_editor(&mut a, &ui);
                if shown {
                    return true;
                }
            }
            // Before Stop: closing the find bar must not interrupt a running statement.
            if text == char::from(SlintKey::Escape).to_string() && ui.get_find_open() {
                close_find(&mut a, &ui);
                return true;
            }
            let running = a.tab().running;
            return match text.chars().next().filter(|_| text.chars().count() == 1) {
                Some(c) if c == char::from(SlintKey::Escape) && running => {
                    stop(&mut a, &ui);
                    true
                }
                Some(c) if c == char::from(SlintKey::F5) => {
                    run(&mut a, &ui, false);
                    true
                }
                _ => false,
            };
        }
        if text == char::from(SlintKey::Space).to_string() || text == "\0" {
            update_completion(&mut a, &ui, false);
            return true;
        }
        if text == char::from(SlintKey::Return).to_string() || text == "\r" {
            run(&mut a, &ui, shift);
            return true;
        }
        if text == char::from(SlintKey::Tab).to_string() || text == char::from(SlintKey::Backtab).to_string() {
            let back = shift || text == char::from(SlintKey::Backtab).to_string();
            switch_relative(&mut a, &ui, back);
            return true;
        }
        // Slint's Backspace is U+0008, the control code of Ctrl+H: Ctrl+Backspace deletes a word, it must not match.
        match ctrl_letter(&text).filter(|_| special_key(&text).is_none()) {
            Some('f') => open_find(&mut a, &ui, false),
            Some('h') => open_find(&mut a, &ui, true),
            Some('n') => new_tab(&mut a, &ui),
            Some('t') if shift => reopen_tab(&mut a, &ui),
            Some('t') => new_tab(&mut a, &ui),
            Some('w') => {
                let i = a.active;
                close_tab(&mut a, &ui, i);
            }
            _ => return false,
        }
        true
    });

    // Typed text is saved without waiting for a run. Kept in a variable: a dropped Timer stops.
    let autosave = slint::Timer::default();
    autosave.start(slint::TimerMode::Repeated, Duration::from_secs(5), {
        let app = app.clone();
        move || {
            if let Ok(mut a) = app.try_borrow_mut() {
                a.autosave(Settings::save);
            }
        }
    });

    // Closing the window asks first when work would be lost, like closing a tab does.
    ui.window().on_close_requested({
        let (weak, app) = (ui.as_weak(), app.clone());
        move || {
            if fixture_run {
                return slint::CloseRequestResponse::HideWindow;
            }
            let (Some(ui), Ok(mut a)) = (weak.upgrade(), app.try_borrow_mut()) else {
                return slint::CloseRequestResponse::KeepWindowShown;
            };
            commit_typing(&mut a, &ui);
            if a.tabs.iter().any(|t| t.running || t.pending() > 0 || t.in_transaction) {
                let tr = ui.global::<Tr>();
                let (title, body, label) = (tr.invoke_quit_title(), tr.invoke_quit_body(), tr.invoke_quit_label());
                ask(&mut a, &ui, Confirm::Quit, title, body, label);
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            if a.can_quit(&ui) {
                slint::CloseRequestResponse::HideWindow
            } else {
                slint::CloseRequestResponse::KeepWindowShown
            }
        }
    });

    // Preferences.
    ui.on_theme_changed({
        let app = app.clone();
        move |index| {
            let mut a = app.borrow_mut();
            // Also fires once at start-up; saving then would rewrite the file (and, with fixtures, the real one).
            if Settings::change(&mut a.settings.theme, theme_name(index)) {
                a.save_settings();
            }
        }
    });
    ui.on_language_changed({
        let app = app.clone();
        move |index| {
            let code = usize::try_from(index)
                .ok()
                .and_then(|i| LANGUAGES.get(i))
                .copied()
                .unwrap_or("");
            let mut a = app.borrow_mut();
            // Same guard as the theme: the start-up notification must not rewrite the file.
            if Settings::change(&mut a.settings.language, code) {
                a.save_settings();
                select_language(&language(&a.settings));
            }
        }
    });
    ui.on_indent_changed({
        let app = app.clone();
        move |index| {
            let width = INDENTS.get(index as usize).copied().unwrap_or(4);
            let mut a = app.borrow_mut();
            // Also fires once at start-up: only a real change is saved.
            if a.settings.indent != width {
                a.settings.indent = width;
                a.save_settings();
                for t in &mut a.tabs {
                    t.editor.set_default_tab(width.into());
                }
            }
        }
    });
    ui.on_open_website(|| {
        // Waiting in a thread reaps the child; a dropped `Child` would stay a zombie until exit.
        std::thread::spawn(|| {
            if let Err(e) = std::process::Command::new("xdg-open")
                .arg(env!("CARGO_PKG_REPOSITORY"))
                .status()
            {
                eprintln!("cannot open the website: {e}");
            }
        });
    });
    // Opens a dialog directly, for the snapshot script.
    #[cfg(debug_assertions)]
    fixtures::open_page(&mut app.borrow_mut(), &ui);
    instance::place(ui.window(), (width, height), pos, maximized);
    ui.show().unwrap();
    instance::activate_when_mapped(&ui);
    slint::run_event_loop().unwrap();
    // Once the window closes, finish queued keyring writes so a final password removal reaches the keyring.
    if let Some(writer) = app.borrow_mut().secret_writes.take() {
        writer.finish();
    }
}

/// `settings.language` for each entry of the Language selector: system, English, Português.
const LANGUAGES: [&str; 3] = ["", "en", "pt_BR"];

/// An unknown locale (`de_DE`) leaves the previous language selected, so fall back to the English source strings
/// explicitly: otherwise going from Português back to System on such a desktop would stay Portuguese.
fn select_language(code: &str) {
    if slint::select_bundled_translation(code).is_err() {
        let _ = slint::select_bundled_translation("");
    }
}

/// A cell value longer than this (in characters), or with a line break, is edited in a window.
const BIG_CELL: usize = 80;

/// `settings.indent` for each entry of the Indentation list.
const INDENTS: [u8; 2] = [2, 4];

/// `settings.theme` for each entry of the Appearance list: system, light, dark.
const THEMES: [&str; 3] = ["", "light", "dark"];

/// The Appearance list index of a `settings.theme` value; anything unknown follows the system.
fn theme_index(theme: &str) -> i32 {
    THEMES.iter().position(|t| *t == theme).unwrap_or(0) as i32
}

/// The `settings.theme` value for an Appearance list index.
fn theme_name(index: i32) -> &'static str {
    THEMES.get(index as usize).copied().unwrap_or("")
}

/// `settings.language`, or the system locale (`LC_ALL`/`LC_MESSAGES`/`LANGUAGE`/`LANG`, minus `.UTF-8`).
fn language(settings: &Settings) -> String {
    if !settings.language.is_empty() {
        return settings.language.clone();
    }
    ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .map(|v| locale_code(&v).to_string())
        .unwrap_or_default()
}

/// `pt_BR.UTF-8` / `pt_BR:en` / `pt_BR@euro` -> `pt_BR`.
fn locale_code(v: &str) -> &str {
    v.split(['.', ':', '@']).next().unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        connections::only_renamed,
        running::{changes_schema, chosen_statements, params_to_ask},
        tree::flatten,
    };
    use std::collections::HashMap;

    #[test]
    fn two_quick_clicks_on_the_same_tab_rename_it() {
        let now = Instant::now();
        let mut previous = None;
        assert!(!tab_click_is_double(&mut previous, 7, now));
        assert!(tab_click_is_double(&mut previous, 7, now + Duration::from_millis(100)));
        assert!(previous.is_none());
        assert!(!tab_click_is_double(&mut previous, 7, now));
        assert!(!tab_click_is_double(&mut previous, 8, now + Duration::from_millis(100)));
    }

    #[test]
    fn each_parameter_is_asked_once_with_its_last_value() {
        let statements = ["SELECT :b, :a".to_string(), "SELECT :a, :b, :c".to_string()];
        let remembered = HashMap::from([("a".to_string(), "42".to_string())]);
        let asked = params_to_ask(&statements, false, &remembered);
        let asked: Vec<_> = asked.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
        assert_eq!(asked, [("b", ""), ("a", "42"), ("c", "")]);
    }

    #[test]
    fn closed_tab_history_selects_the_clicked_entry_and_rejects_bad_indexes() {
        assert_eq!(closed_history_index(4, 0), Some(0));
        assert_eq!(closed_history_index(4, 3), Some(3));
        assert_eq!(closed_history_index(4, 4), None);
        assert_eq!(closed_history_index(4, -1), None);
    }

    fn conn(id: &str) -> ConnConfig {
        ConnConfig {
            id: id.into(),
            name: id.into(),
            ..Default::default()
        }
    }

    #[test]
    fn themes_and_their_indexes_agree() {
        for (i, t) in THEMES.iter().enumerate() {
            assert_eq!(theme_index(t), i as i32);
            assert_eq!(theme_name(i as i32), *t);
        }
        assert_eq!(theme_index("bogus"), 0);
    }

    #[test]
    fn locale_code_drops_encoding_fallbacks_and_modifier() {
        assert_eq!(locale_code("pt_BR:en"), "pt_BR");
        assert_eq!(locale_code("pt_BR.UTF-8"), "pt_BR");
        assert_eq!(locale_code("pt_BR@euro"), "pt_BR");
        assert_eq!(locale_code("C"), "C");
    }

    #[test]
    fn the_tree_lists_only_the_connection_the_sidebar_shows() {
        let conns = [conn("a"), conn("b")];
        let mut nodes = HashMap::new();
        // Nothing is shown without a connection picked, or before its databases are known.
        assert!(flatten(&conns, &nodes, None, None, "…", "none", "").0.is_empty());
        assert!(flatten(&conns, &nodes, Some("a"), None, "…", "none", "").0.is_empty());
        for id in ["a", "b"] {
            nodes.insert(
                id.to_string(),
                ConnNode {
                    dbs: vec![DbNode {
                        name: format!("{id}-shop"),
                        expanded: true,
                        loaded: true,
                        tables: vec!["users".into(), "orders".into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            );
        }
        let (rows, refs) = flatten(&conns, &nodes, Some("a"), Some(Node::Table(0, 0, 1)), "…", "none", "");
        let labels: Vec<String> = rows.iter().map(|r| r.label.to_string()).collect();
        assert_eq!(labels, ["a-shop", "users", "orders"]);
        assert_eq!((rows[0].depth, rows[1].depth), (0, 1));
        assert_eq!(refs[2], Node::Table(0, 0, 1));
        assert!(rows[2].selected && !rows[1].selected);
        // The other connection's databases are not in the list, and its index is the one the nodes carry.
        let (_, refs) = flatten(&conns, &nodes, Some("b"), None, "…", "none", "");
        assert_eq!(refs[0], Node::Db(1, 0));

        nodes.get_mut("a").unwrap().dbs[0].expanded = false;
        let (rows, refs) = flatten(&conns, &nodes, Some("a"), None, "…", "none", "ord");
        assert_eq!(refs, [Node::Db(0, 0), Node::Table(0, 0, 1)]);
        assert!(rows[0].expanded && rows[1].label == "orders");
        assert!(!nodes["a"].dbs[0].expanded);
    }

    #[test]
    fn an_empty_database_says_so_and_an_error_is_marked() {
        let conns = [conn("a")];
        let mut nodes = HashMap::new();
        nodes.insert(
            "a".to_string(),
            ConnNode {
                dbs: vec![DbNode {
                    name: "d".into(),
                    expanded: true,
                    loaded: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
        );
        let (rows, _) = flatten(&conns, &nodes, Some("a"), None, "…", "none", "");
        assert_eq!(rows[1].label, "none");
        nodes.get_mut("a").unwrap().error = Some("refused".into());
        let (rows, _) = flatten(&conns, &nodes, Some("a"), None, "…", "none", "");
        assert!(rows[0].error && rows[0].label == "refused");
    }

    #[test]
    fn run_sends_only_what_was_chosen() {
        let text = "SELECT 1;\nDELETE FROM t";
        let pick = |text: &str, sel, caret, all| chosen_statements(text, sel, caret, all, true);
        assert_eq!(pick(text, None, 2, false).unwrap(), ["SELECT 1"]);
        assert_eq!(pick(text, None, 2, true).unwrap().len(), 2);
        assert_eq!(pick(text, Some(0..9), 0, false).unwrap(), ["SELECT 1"]);
        let t = "CREATE TRIGGER x AFTER INSERT ON t BEGIN DELETE FROM u; END";
        assert_eq!(pick(t, Some(0..t.len()), 0, false).unwrap(), [t]);
        // Nothing from a routine on runs without selecting it: not a line of its body, not what follows it.
        let script = format!("SELECT 1;\n{t};\nDELETE FROM v");
        assert_eq!(pick(&script, None, 0, false).unwrap(), ["SELECT 1"]);
        for caret in [10, script.find("END").unwrap(), script.len()] {
            assert_eq!(pick(&script, None, caret, false), None, "{caret}");
        }
        assert_eq!(pick(&script, None, 0, true), None);
        assert_eq!(pick(&script, Some(0..script.len()), 0, false), None);
        // The same with no `;` before the routine.
        let script = "SELECT 1\nCREATE TRIGGER x AFTER INSERT ON t BEGIN DELETE FROM a; DELETE FROM b; END";
        assert_eq!(pick(script, None, script.find("FROM b").unwrap(), false), None);
    }

    #[test]
    fn a_selected_trigger_is_really_created() {
        let mut d = db::sqlite::connect(":memory:").unwrap();
        d.execute("CREATE TABLE t (x)", 1).unwrap();
        let text = "SELECT 1;\nCREATE TRIGGER g AFTER INSERT ON t BEGIN\n DELETE FROM t;\n SELECT 2;\nEND;";
        let sel = text.find("CREATE TRIGGER").unwrap()..text.len();
        for sql in chosen_statements(text, Some(sel), 0, false, false).unwrap() {
            d.execute(&sql, 1).unwrap();
        }
        let db::Outcome::Rows(r) = d
            .execute("SELECT name FROM sqlite_master WHERE type = 'trigger'", 2)
            .unwrap()
        else {
            panic!("expected rows")
        };
        assert_eq!(r.rows, [[Some("g".to_string())]]);
    }

    #[test]
    fn typed_text_is_saved_without_a_run_and_only_a_rename_keeps_the_sessions() {
        let settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), true);
        assert!(!app.autosave(Settings::save), "nothing changed");
        app.tabs[0].editor.insert("SELECT 1");
        assert!(app.autosave(Settings::save));
        assert_eq!(app.settings.tabs[0].text, "SELECT 1");
        assert!(!app.autosave(Settings::save));

        let old = conn("a");
        let renamed = ConnConfig {
            name: "b".into(),
            ..old.clone()
        };
        let moved = ConnConfig {
            host: "other".into(),
            ..renamed.clone()
        };
        assert!(only_renamed(&old, &renamed) && !only_renamed(&old, &moved));
    }

    #[test]
    fn text_typed_before_any_connection_comes_back() {
        let mut app = App::new(Settings::default(), Default::default(), true);
        app.tabs[0].editor.insert("SELECT 1");
        let settings = Settings {
            tabs: app.saved_tabs(),
            ..Default::default()
        };
        let app = App::new(settings, Default::default(), false);
        assert_eq!(app.tabs[0].editor.buf.text(), "SELECT 1");
        assert_eq!(app.tabs[0].conn, None);
    }

    #[test]
    fn autosave_retries_unchanged_tabs_after_a_write_failure() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), false);
        app.add_tab(None, String::new(), "SELECT 1", None);
        assert!(!app.autosave(|_| Err(std::io::Error::other("disk full"))));
        assert!(ui.get_settings_save_error().contains("disk full"));
        assert!(app.autosave(|settings| {
            assert_eq!(settings.tabs[0].text, "SELECT 1");
            Ok(())
        }));
        assert!(ui.get_settings_save_error().is_empty());
        assert!(!app.autosave(|_| panic!("already saved")));
    }

    #[test]
    fn autosave_tracks_tab_metadata_and_reordering_without_editor_edits() {
        let mut app = App::new(Settings::default(), Default::default(), true);
        app.tabs[0].editor.load("SELECT 1");
        app.add_tab(None, String::new(), "SELECT 2", None);
        assert!(app.autosave(Settings::save));
        app.tabs.swap(0, 1);
        app.tabs[0].title = Some("Second query".into());
        app.tabs[0].db = "reporting".into();
        assert!(app.autosave(Settings::save));
        let saved = &app.settings.tabs[0];
        assert_eq!(saved.text, "SELECT 2");
        assert_eq!(saved.title.as_deref(), Some("Second query"));
        assert_eq!(saved.db, "reporting");
        let original = saved.text.as_ptr();
        assert!(!app.autosave(|_| panic!("idle autosave must not write")));
        assert_eq!(app.settings.tabs[0].text.as_ptr(), original);
    }

    #[test]
    fn saves_remain_blocked_if_the_original_settings_could_not_be_backed_up() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), false);
        app.settings_load_error = Some("backup failed".into());
        assert!(!app.persist_settings(|_| panic!("must preserve the original settings")));
        assert!(ui.get_settings_save_error().contains("backup failed"));
    }

    #[test]
    fn an_old_file_picker_cannot_change_a_new_connection_dialog() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), true);
        open_connection_dialog(&mut app, &ui, None);
        let old = app.file_pick;
        open_connection_dialog(&mut app, &ui, None);
        ui.set_c_kind(2);
        handle_event(
            &mut app,
            &ui,
            Event::PickedFile {
                request: old,
                path: "/tmp/old.sqlite".into(),
            },
        );
        assert!(ui.get_c_path().is_empty());
        let request = app.file_pick;
        handle_event(
            &mut app,
            &ui,
            Event::PickedFile {
                request,
                path: "/tmp/current.sqlite".into(),
            },
        );
        assert_eq!(ui.get_c_path().as_str(), "/tmp/current.sqlite");
    }

    #[test]
    fn the_database_box_always_lists_the_tabs_own_database() {
        let settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), true);
        let node = ConnNode {
            dbs: vec![DbNode {
                name: "shop".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        app.nodes.insert("a".into(), node);
        app.tabs[0].db = "shop".into();
        assert_eq!(app.db_choices(), ["shop"]);
        // After `CREATE DATABASE x; USE x` the loaded list does not have it yet.
        app.tabs[0].db = "x".into();
        assert_eq!(app.db_choices(), ["shop", "x"]);
    }

    #[test]
    fn saved_tabs_stay_in_the_settings_after_start_up() {
        let mut settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        settings.tabs.push(SavedTab {
            conn: "a".into(),
            text: "SELECT 1".into(),
            ..Default::default()
        });
        let app = App::new(settings, Default::default(), false);
        assert_eq!((app.tabs.len(), app.settings.tabs.len()), (1, 1));
    }

    #[test]
    fn startup_shows_the_last_connection_even_if_another_connection_has_the_last_saved_tab() {
        let settings = Settings {
            connections: vec![conn("a"), conn("b")],
            last_connection: "b".into(),
            tabs: vec![SavedTab {
                conn: "a".into(),
                text: "SELECT 1".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), false);
        assert_eq!(app.side.as_deref(), Some("b"));
        assert_eq!(app.tab().conn.as_deref(), Some("b"));
        assert_eq!(app.saved_tabs(), app.settings.tabs);
    }

    #[test]
    fn a_renamed_empty_tab_is_saved_and_restored() {
        let mut app = App::new(Settings::default(), Default::default(), true);
        app.tabs[0].title = Some("Scratch pad".into());
        let saved = app.saved_tabs();
        assert_eq!(saved.len(), 1);
        let restored = App::new(
            Settings {
                tabs: saved,
                ..Default::default()
            },
            Default::default(),
            false,
        );
        assert_eq!(restored.tabs[0].title.as_deref(), Some("Scratch pad"));
    }

    #[test]
    fn the_reload_after_apply_ignores_the_editor_and_a_running_tab_takes_no_edits() {
        let settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), true);
        let job = Job {
            statements: vec!["SELECT * FROM t".into()],
            database: "main".into(),
            browse: None,
            origin: None,
        };
        let id = app.tabs[0].id;
        app.tabs[0].last = Some(Rc::new(job.clone()));
        app.tabs[0].editor.insert("DELETE FROM t");
        assert_eq!(app.reload_job(id), Some((0, job)));
        let set = db::RowSet {
            columns: vec![],
            rows: vec![],
            truncated: false,
            binary: vec![],
            repr: vec![],
        };
        app.tabs[0].shown = Shown::Rows(Rc::new(GridModel::new(RowsData::new(set, None, Kind::Sqlite))));
        assert!(app.editable_grid().is_some());
        app.tabs[0].running = true;
        assert!(app.editable_grid().is_none());
        assert_eq!(app.saved_tabs()[0].text, "DELETE FROM t");
    }

    #[test]
    fn a_value_still_in_the_cell_editor_becomes_a_pending_change() {
        let settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), true);
        let set = db::RowSet {
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![Some("1".into()), Some("Ana".into())]],
            truncated: false,
            binary: vec![false; 2],
            repr: vec![],
        };
        app.tabs[0].shown = Shown::Rows(Rc::new(GridModel::new(RowsData::new(set, None, Kind::Sqlite))));
        app.typing = Some((app.tabs[0].id, 0, 1, "Anna".into()));
        // Switching tabs first, as Ctrl+Tab does: the value still goes to the tab it was typed in.
        app.add_tab(Some("a".into()), String::new(), "", None);
        assert!(app.commit_typing());
        assert_eq!((app.tabs[0].pending(), app.tabs[1].pending()), (1, 0));
        assert!(!app.commit_typing(), "only once");
    }

    #[test]
    fn deleting_a_connection_removes_only_its_own_tabs() {
        let settings = Settings {
            connections: vec![conn("a"), conn("b")],
            ..Default::default()
        };
        let mut app = App::new(settings, Default::default(), true);
        app.add_tab(Some("b".into()), String::new(), "SELECT 2", None);
        app.forget_connection("a");
        assert_eq!(app.settings.connections.len(), 1);
        assert_eq!(app.saved_tabs()[0].text, "SELECT 2");
        assert_eq!(app.tabs.len(), 1);
    }

    #[test]
    fn only_a_statement_that_can_change_tables_drops_the_completion_cache() {
        let run = |s: &[&str]| changes_schema(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert!(run(&["SELECT 1", "-- x\nDrop TABLE t"]));
        assert!(run(&["CALL rebuild()"]));
        assert!(run(&["/*!50001 CREATE VIEW v AS SELECT 1 */"]));
        assert!(!run(&["SELECT 'drop'", "UPDATE t SET a = 1"]));
    }

    /// A real window with nowhere to draw, for the code that reacts to answers and edits. One platform per thread.
    fn window() -> Main {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
        struct Headless;
        impl slint::platform::Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }
        // Fails when this thread already has it, which is fine.
        let _ = slint::platform::set_platform(Box::new(Headless));
        Main::new().unwrap()
    }

    #[test]
    fn run_script_includes_unselected_statements_and_still_asks_about_a_delete() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), true);
        let editor = &mut app.tab().editor;
        editor.load("SELECT 1;\nDELETE FROM t");
        editor.buf.select(0..8);
        running::run_script(&mut app, &ui);
        let Some(Confirm::RunWithoutWhere { job, .. }) = app.confirm else {
            panic!("the script must ask before deleting all rows");
        };
        assert_eq!(job.statements, ["SELECT 1", "DELETE FROM t"]);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn reopening_a_browse_tab_does_not_resubmit_its_query() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), true);
        fixtures::apply(&mut app, &ui, 2);
        let tabs = app.tabs.len();
        let result = app.tab().grid().unwrap().clone();
        activate(&mut app, &ui, 0);
        browse(&mut app, &ui, 0, 1, 0);
        assert_eq!(app.tabs.len(), tabs);
        assert!(Rc::ptr_eq(app.tab().grid().unwrap(), &result));
        assert!(app.tab().last.is_none());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_stale_script_error_opens_the_executed_sql_instead_of_selecting_new_text() {
        let ui = window();
        let mut app = App::new(Settings::default(), ui.as_weak(), true);
        fixtures::apply(&mut app, &ui, 2);
        activate(&mut app, &ui, 0);
        assert!(ui.get_can_go_to_error());
        inspect_result_sql(&mut app, &ui, true);
        assert!(app.tab().editor.buf.selection().is_some());
        app.tab().editor.load("SELECT 99");
        refresh_editor(&mut app, &ui);
        assert!(!ui.get_can_go_to_error());
        inspect_result_sql(&mut app, &ui, true);
        assert!(ui.get_sql_preview_open());
        assert!(ui.get_sql_preview_text().contains("JOIN orders"));
    }

    /// One connection `a` whose sidebar node (run 2) is waiting, and its tab in the database `shop`.
    fn waiting_app(ui: &Main) -> App {
        let settings = Settings {
            connections: vec![conn("a")],
            ..Default::default()
        };
        let mut app = App::new(settings, ui.as_weak(), true);
        app.nodes.insert(
            "a".into(),
            ConnNode {
                run: 2,
                loading: true,
                ..Default::default()
            },
        );
        app.tabs[0].db = "shop".into();
        app
    }

    #[test]
    fn an_answer_from_an_older_sidebar_session_is_dropped() {
        let ui = window();
        let mut app = waiting_app(&ui);
        let answer = |run, result| Event::Databases {
            conn: "a".into(),
            run,
            result,
        };
        handle_event(&mut app, &ui, answer(1, Err("old host".into())));
        assert!(app.nodes["a"].error.is_none() && app.nodes["a"].loading);
        handle_event(&mut app, &ui, answer(2, Ok(vec!["x".into(), "y".into()])));
        assert_eq!(app.nodes["a"].dbs.len(), 2);
    }

    #[test]
    fn a_shorter_table_list_from_completion_redraws_the_tree() {
        let ui = window();
        let mut app = waiting_app(&ui);
        app.nodes.get_mut("a").unwrap().dbs = vec![DbNode {
            name: "shop".into(),
            expanded: true,
            loaded: true,
            tables: vec!["a".into(), "b".into(), "c".into()],
            ..Default::default()
        }];
        refresh_tree(&mut app, &ui);
        assert!(app.rows.contains(&Node::Table(0, 0, 2)));
        let event = Event::CompletionSchema {
            conn: "a".into(),
            db: "shop".into(),
            generation: 0,
            requested: Vec::new(),
            result: Ok((Some(vec!["a".into()]), Vec::new())),
        };
        handle_event(&mut app, &ui, event);
        // A row left over would index past the list, and a double click on it would crash.
        assert!(app.rows.contains(&Node::Table(0, 0, 0)));
        assert!(!app.rows.contains(&Node::Table(0, 0, 2)));
    }

    #[test]
    fn a_closed_popup_stays_closed_until_something_is_typed() {
        let ui = window();
        let mut app = waiting_app(&ui);
        app.nodes.get_mut("a").unwrap().dbs = vec![DbNode {
            name: "shop".into(),
            ..Default::default()
        }];
        app.tabs[0].editor.insert("SELECT * FROM us");
        let columns = |app: &mut App| {
            let event = Event::CompletionSchema {
                conn: "a".into(),
                db: "shop".into(),
                generation: 0,
                requested: Vec::new(),
                result: Ok((Some(vec!["users".into()]), Vec::new())),
            };
            handle_event(app, &ui, event);
        };
        update_completion(&mut app, &ui, true);
        columns(&mut app);
        assert!(app.completion_open, "late columns open it");
        // Any edit closes it, Format SQL included.
        format_sql(&mut app, &ui);
        assert!(!app.completion_open && app.completion.is_empty());
        columns(&mut app);
        assert!(!app.completion_open, "and it stays closed");
    }

    #[test]
    fn an_old_connection_test_answers_nobody() {
        let ui = window();
        let mut app = waiting_app(&ui);
        open_connection_dialog(&mut app, &ui, None);
        let old = app.test_run;
        open_connection_dialog(&mut app, &ui, None);
        handle_event(
            &mut app,
            &ui,
            Event::Tested {
                run: old,
                result: Ok(()),
            },
        );
        assert!(ui.get_c_test_message().is_empty());
        let run = app.test_run;
        app.tested_form = Some(connections::TestForm::from_ui(&ui));
        handle_event(&mut app, &ui, Event::Tested { run, result: Ok(()) });
        assert!(!ui.get_c_test_message().is_empty());
    }

    #[test]
    fn editing_test_fields_invalidates_pending_and_successful_tests() {
        let ui = window();
        let mut app = waiting_app(&ui);
        open_connection_dialog(&mut app, &ui, None);
        app.tested_form = Some(connections::TestForm::from_ui(&ui));
        let run = app.test_run;
        ui.set_c_host("other.test".into());
        handle_event(&mut app, &ui, Event::Tested { run, result: Ok(()) });
        assert!(ui.get_c_test_message().is_empty());
        assert!(!ui.get_c_test_ok());

        app.tested_form = Some(connections::TestForm::from_ui(&ui));
        let run = app.test_run;
        handle_event(&mut app, &ui, Event::Tested { run, result: Ok(()) });
        assert!(ui.get_c_test_ok());
        ui.set_c_user("other-user".into());
        connections::invalidate_connection_test(&mut app, &ui);
        assert!(!ui.get_c_test_ok());
        assert!(ui.get_c_test_message().is_empty());
    }

    #[test]
    fn a_changed_server_requires_a_new_credential_for_test_and_save() {
        let ui = window();
        let mut app = App::new(
            Settings {
                connections: vec![ConnConfig {
                    id: "server".into(),
                    kind: Kind::MySql,
                    host: "old.test".into(),
                    user: "dbuser".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ui.as_weak(),
            true,
        );
        app.typed_passwords.insert("server".into(), "old password".into());
        open_connection_dialog(&mut app, &ui, Some(0));
        ui.set_c_host("other.test".into());
        let run = app.test_run;
        connect_test(&mut app, &ui);
        assert_eq!(app.test_run, run);
        assert!(!ui.get_c_test_message().is_empty());
        connect_save(&mut app, &ui);
        assert_eq!(app.settings.connections[0].host, "old.test");
        assert!(ui.get_connect_open());
        assert!(app.pending_secrets.is_empty());
    }

    #[test]
    fn converting_to_sqlite_defers_password_removal_and_invalidates_old_replies() {
        let ui = window();
        let mut app = App::new(
            Settings {
                connections: vec![ConnConfig {
                    id: "server".into(),
                    kind: Kind::MySql,
                    host: "old.test".into(),
                    database: "old_db".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ui.as_weak(),
            false,
        );
        app.settings_load_error = Some("unable to save".into());
        let tab = app.tab();
        tab.running = true;
        let (id, run) = (tab.id, tab.run);
        open_connection_dialog(&mut app, &ui, Some(0));
        ui.set_c_kind(2);
        ui.set_c_path(":memory:".into());
        connect_save(&mut app, &ui);
        let cfg = &app.settings.connections[0];
        assert_eq!(cfg.kind, Kind::Sqlite);
        assert_ne!(cfg.id, "server");
        assert!(matches!(app.pending_secrets.as_slice(), [connections::SecretWrite::Delete(old)] if old == "server"));
        assert!(app.secret_writes.is_none());
        assert!(!app.tab().running);
        assert!(matches!(app.tab().shown, Shown::Nothing));
        handle_event(
            &mut app,
            &ui,
            Event::Ran {
                tab: id,
                run,
                result: Err("old reply".to_owned().into()),
                in_transaction: false,
                database: Some("wrong_db".into()),
            },
        );
        handle_event(
            &mut app,
            &ui,
            Event::Applied {
                tab: id,
                run,
                result: Err("old Apply".into()),
            },
        );
        assert!(app.tab().db.is_empty());
        assert!(matches!(app.tab().shown, Shown::Nothing));
        assert!(app.confirm.is_none());
    }

    #[test]
    fn closed_history_limits_count_and_text_and_drops_deleted_connections() {
        let ui = window();
        let mut app = waiting_app(&ui);
        let mut tab = app.tabs.remove(0);
        for n in 0..=CLOSED_TAB_LIMIT {
            tab.editor.load(&format!("SELECT {n}"));
            app.remember_closed("a".into(), &tab);
        }
        assert_eq!(app.closed.len(), CLOSED_TAB_LIMIT);
        assert_eq!(app.closed[0].text, "SELECT 1");
        app.closed[0].text = "x".repeat(CLOSED_TEXT_LIMIT - 1);
        app.remember_closed("a".into(), &tab);
        assert!(app.closed.iter().map(|t| t.text.len()).sum::<usize>() <= CLOSED_TEXT_LIMIT);
        assert_eq!(app.closed[0].text, "SELECT 2");
        app.forget_connection("a");
        assert!(app.closed.is_empty());
    }
}

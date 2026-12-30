# AGENTS.md: FastDB

Notes for AI agents and contributors. Read this before changing anything.


## What this is

A **light and fast** Linux desktop database client in Rust + Slint, in the style of HeidiSQL and DBeaver but small. Priorities: fast start, low memory, simplicity. It was started from the FastHello template (see its `docs/UI-STYLE.md` for the shared look of the Fast apps; `family.slint`, `about.slint`, `controls.slint`, `instance.rs` and `files.rs` are copied from there).

What it does: saved connections (MariaDB, MySQL, SQLite), a schema tree, **query tabs** (each an SQL editor with syntax colors, plus its result, on its own database session), run and stop, find and replace in the SQL, `:name` bind parameters, table browsing, editing cells of a table with a primary key (applied only on request, in one transaction), CSV export. Passwords are in the system keyring.

Editing a result: the tab's own browse, or a plain one-table SELECT typed by hand (`sql::single_table`, a small tokenizer, which must read comments and strings as the server does and refuses what it cannot be sure of: a wrong yes writes to a row the person never saw; `editable_table` in `worker.rs` maps each result column to a real one, locks computed/aliased/duplicate ones, and sets `key_hidden` when the primary key is not selected). Not built yet (named so nobody assumes they exist): other engines (PostgreSQL, SQL Server: one new file implementing `Driver` plus one `Kind` variant), TLS for MySQL/MariaDB, paging of big results, `DELIMITER` in scripts, editing views/routines/indexes.

## Layout

```txt
Cargo.toml                workspace, release/fast profiles
crates/core/              UI-independent logic, unit-tested without a window. No Slint here, so a CLI can reuse it
  db/mod.rs                 the extension point: `trait Driver` (one live session), `Kind` (engine: quoting, port, browse SQL), `ConnConfig`, `Outcome`
  db/sqlite.rs, mysql.rs    the drivers (MySQL and MariaDB share one); db/edits.rs turns grid edits into bound UPDATE/INSERT/DELETE
  sql.rs                    finds statements in a script (quotes, comments, backslash rules per engine) and the one under the caret
  completion.rs             editor suggestions (tables, fields, functions, keywords) for the statement under the caret; the app loads the schema into `DbNode`, whose `tables` the tree also indexes, so whoever writes them calls `refresh_tree`
  secrets.rs                passwords in the keyring (`oo7`); blocking D-Bus calls, so only from threads
  csv.rs                    CSV writer
  settings.rs, files.rs     settings TOML (window, theme, language, `connections`, the open `tabs`, restored at start and saved on a normal exit); private atomic writes
crates/app/               Slint UI + main.rs; build.rs compiles ui/ and bundles translations/
  src/main.rs               the application state (`App`: tabs, tree nodes, dialogs), the handler registrations and the tab, grid-edit and key handlers; worker answers come back through `Event`
  src/running.rs            running a tab's SQL: what is sent, `:name` values, the no-WHERE question, Stop, the answer
  src/suggest.rs            completion in the window: loading the schema, showing and taking a suggestion
  src/tree.rs               the sidebar: connection shown, schema tree, table browse
  src/connections.rs        the connection dialog (add, edit, test, choose a file) and delete
  src/worker.rs             `Session` (a thread owning one `Driver`, fed jobs; Stop), `run_script`, the `Event`s and the `EVENTS` queue
  src/grid.rs               `RowsData` (the rows), `Edits` (pending changes) and `GridModel`, a Slint model that builds a row only when the grid asks
  src/fixtures.rs           canned data and `open_page` for the snapshot script (debug builds only)
  ui/main.slint (window, Tr global, Preferences, About), tree.slint, grid.slint, dialogs.slint (Dialog shell, ConnectDialog, ConfirmDialog, ApplyDialog, ParamsDialog), find.slint (Ctrl+F / Ctrl+H bar)
crates/app/src/instance.rs  one window: a second start sends `show` over `$XDG_RUNTIME_DIR/<crate>.sock` and exits; the running one is raised. Identical in every Fast app (this is the master): change it here and copy it to the others
crates/core/src/files.rs  private (0700/0600) atomic writes and `read_or_backup` (a bad file is kept as `<name>.bad.<time>`, never over an older backup). Identical in every Fast app (this is the master): change it here and copy it to the others
packaging/                .desktop, SVG icon, 256px PNG icon (the AppImage .DirIcon), metainfo (AppImage, Flatpak and CI validation)
appimage/build.sh         AppImage + .zsync (host libs, not bundled); CI: appimage.yml
flatpak/                  manifest, build.sh (vendors crates, builds outside the repo: `~/.cache/fastdb-flatpak`), new-signing-key.sh, signing-key.b64 (public half, after you run it); CI: flatpak.yml
docs/                     landing page (`site/index.html`, deployed with the Flatpak remote), `screenshots/`, FLATPAK-SIGNING.md, FLATHUB.md, ICON-STYLE.md and UI-STYLE.md (the shared icon and window rules of the Fast apps; the UI values live in `crates/app/ui/family.slint`, and the About card and Preferences row in `about.slint`; both are copied verbatim into every app, together with `controls.slint` (`TabBar`, `TabItem`, `MenuButton`, `CloseButton`, `StepButton`, `PlusIcon`, `AlertIcon`, `Icon`, `NeutralBadge`, `FilterBar`, `SearchBox`, `IconButton`, `GhostButton`, `DangerButton`), and the shared icons in `ui/icons/`, of which each app keeps only those it uses)
README.md, BUILD.md       what users read / build, settings and details (keep both in step with behaviour)
dev/gen_po.py             writes the .po files from one table
scripts/ui-snapshot.sh    renders pages on a private Xvfb with canned data (crates/app/src/fixtures.rs, debug builds only, env FASTDB_FIXTURES=empty|single|many, FASTDB_PAGE=main|completion|history|settings|about|cell|connect|apply|confirm|rename|find|replace|params) to target/ui-snapshots/
```

## Commands

```bash
cargo build --profile fast    # iteration build, no LTO
cargo build --release         # thin LTO
cargo test                    # unit tests
```

System deps: `libfontconfig-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-dev libxcb1-dev`. No GL/Skia/femtovg.

## Code conventions: Editing code

- Use the Edit tool for code changes. Don't splice files with sed, awk, python or heredocs through Bash.
- After editing Rust, run `cargo fmt && cargo clippy -- -D warnings && cargo test`. Re-read the surrounding block to confirm no braces, lines or whole components (e.g. pages) were deleted.
- After changing dependencies (`Cargo.toml` or `Cargo.lock`), also run `cargo audit`: CI runs it and fails on known vulnerabilities (warnings such as "unmaintained" do not fail). Fix with `cargo update -p <crate>`.
- After any change, also run `cargo build --profile fast` so the binary is built and cached for the owner's manual testing.

## Architecture decisions (inherited from FastMoji, measured there)

- **The open cell editor is not yet an edit.** `grid.slint` reports what is typed (`cell-typing`), and anything that leaves or rewrites the grid calls `commit_typing` first; a new such path must too. The editor closes when `grid-key` (`GridModel::serial`) changes.
- `sql::at` gives the statement that ended on the caret's line, not the next one: running the next one from a trailing comment can delete.
- A table that cannot roll back (`Driver::transactional`) is read-only, because `apply` relies on the rollback. A column that returned bytes (`RowSet::binary`) is locked whatever its declared type.
- Apply checks the selected original table columns in the UPDATE or DELETE itself, so a separate check cannot race the write. SQLite storage types matter because bytes and text can look identical. A replaced row with identical selected values needs a version column to be distinguishable.
- MySQL Apply opens the target table inside the edit transaction to hold its metadata lock while checking rollback support and writing. MySQL temporary tables are read-only. Apply refuses to reconnect, and a missing commit acknowledgement requires a fresh result before another attempt.
- A MySQL trigger can write to a nontransactional table. Read rollback warnings before issuing any other query and require a fresh result if the rollback was incomplete or could not be verified.
- CSV export uses `csv::save`, never `files::write_atomic`, which would chmod the person's folder to 0700.

- **Software renderer only** (`winit` + `software`, forced in `main.rs` and in `Cargo.toml` features with `default-features = false`): ~27 MB RSS versus ~108 MB with the GL renderer.
- No async runtime. Scans/work in threads, results handed to the UI thread with `slint::invoke_from_event_loop`. Here: **one `Session` (thread + connection) per query tab, opened on its first run, and one per connection for the tree.** A slow query in one tab must never block another tab or the tree, and `USE`, transactions and Stop belong to the tab. Closing a tab drops its `Session`, which ends the thread and closes the connection. A job is a closure over the live driver that returns an `Event`; an answer carries the tab id and a run counter, so one for a closed tab or an older run is ignored.
- Stop: `Session::stop` sets a flag (statements of a script that have not started are skipped) and calls the driver's `canceller` on its own thread (SQLite `interrupt`; MySQL opens a second connection and runs `KILL QUERY`, so it is never on the UI thread). A stopped run is `Err("")`, not an error message. The flag is cleared in `submit` (UI thread), never by the job, or a Stop pressed while connecting is forgotten.
- The worker waits for a cancellation already sent before reporting the job complete. A delayed MySQL cancellation targets the session and could hit the next query.
- **Only `run` reads the editor.** The reload after Apply and a table browse send their own `Job` through `submit`: reading the editor there executed whatever had been typed since.
- **Do not try to find where a routine body ends** by counting `BEGIN`/`END` (both can be column names). Two attempts ran the wrong statements, and the MySQL library accepts several at once. `sql::first_body` blocks unselected runs from the first routine on.
- While a tab runs, `editable_grid` refuses edits and Apply. `Driver::apply` refuses an open transaction (MySQL's `BEGIN` would commit it) and rolls back a failed `COMMIT`. A session that drops with a transaction open answers the next job with `db::LOST`; MySQL has no state accessor, so `in_transaction` probes with a savepoint, only after a statement that can open or end one (`may_change_tx`; the probe clears `SHOW WARNINGS`). The same state rides back on `Event::Ran`, so closing a tab or the window asks first.
- A browse asks the server for `BROWSE_ROWS + 1` rows and `run_script` cuts to `BROWSE_ROWS`: that is how it knows the table had more.
- No cell editor opens while the tab runs (`edit-start` answers true): the text window remembers only row and column, and would save into the next result.
- A SQLite table whose primary key has no declared type (or `ANY`/`BLOB`) is read-only (`worker::is_untyped`): it can hold `1` and `'1'`, and an edit bound as text would write to the wrong one. Do not bring back a retry that guesses the key's type.
- A display limit stops retaining rows. MySQL and MariaDB results are still read to completion because a `SELECT` can call a function that writes. SQLite statements that can write must also be stepped to completion, since `RETURNING` can yield rows before a deferred constraint rejects the write.
- Everything the UI thread builds from the database must not need the live driver: that is why quoting, the engine's backslash rule and the browse SQL are on `Kind`, not on `Driver`.
- The keyring is only asked for server engines (a SQLite file has no password), only from threads, and a missing keyring is reported but does not stop a connection (a server with no password works).
- Never hold a `RefCell` borrow while calling something that makes Slint re-read a model. The grid is the one model that is not a `VecModel`: `GridModel` builds a row per `row_data` call and tells Slint with `ModelNotify` when an edit changes one.
- Keep dependencies few and light.
- MySQL and MariaDB sessions turn off `NO_BACKSLASH_ESCAPES` in the connection `init`: `sql.rs` (split, the WHERE question, `single_table`) reads `\` as an escape, and without that line a server in this mode runs a `DELETE` hidden in what looks like a string. Not covered: a `SET sql_mode` typed later in the session, and `ANSI_QUOTES`.
- `slint::set_xdg_app_id` comes after `BackendSelector::select()` and before `Main::new()`. It uses `FLATPAK_ID` when set, so a Devel build matches its renamed desktop file.
- Slint notes: a `VerticalLayout` inside a `ScrollView` needs `alignment: start`, or a short list spreads its rows over the window; read-only `TextInput` (one per block) makes text selectable; use `content-y` (not `viewport-y`); a callback named `close` shadows a builtin (use `dismiss`); `FocusScope.capture-key-pressed` intercepts keys before `LineEdit`; a wrapped read-only `TextInput` in a nested layout reports one line of height, so give it room with `min-height`, estimated from the available width (a fixed character count leaves a blank band under lines that still fit on one line); `Text` and `TextInput` have no `padding`, so put the space in the parent layout's `spacing` or `padding`.

- **Bind parameters** (`sql::params`, `sql::bind`): `:name` is replaced by the typed text before the job is built for `submit`, so `tab.last` (the reload after Apply) holds bound SQL and does not ask again. Values are raw SQL on the owner's choice, and live in memory only (`App::bind_values`). A leftover `:name` is only an error from the server (rusqlite checks the parameter count), so do not send one: `run` skips the dialog only when `submit` is certain to refuse. `sql::format` pads parameters with a space, or the `sqlformat` crate turns `id=:id` into `id =: id`.
- **Format SQL can change meaning:** `sqlformat` has split `0x41` into `0 x41` (valid SQL, another value) and rewritten the string after `'a\\'`. So `sql::format` compares `pieces` (words, quoted text, comments, other characters) before and after, and returns `None` on any difference: never replace that with a list of known bad inputs. `b'01'` and `@@name` are refused up front, because the pieces cannot tell they came apart. SQLite uses its `SQLServer` dialect, or `[a name]` gets padded. Check a new library version against a real engine.
- A result stops at `MAX_ROWS` rows or `MAX_BYTES` of retained data, whichever comes first. Count row and cell storage as well as value text, and set `truncated` for either limit.
- **Window logic is tested** in `main.rs` with `window()`, a headless platform: no extra dependency. Late answers that can be stale carry a number: sidebar lists (`ConnNode::run`), connection tests (`App::test_run`), completion (`schema_generation`) and runs (a tab's `run`).
- **Find bar** (`find.slint`, from FastEdit): Esc is handled in `app_key`, before Stop, so closing the bar never interrupts a query. Slint's Backspace is U+0008, the control code of Ctrl+H: `app_key` drops special keys before reading the Ctrl letter. `arrive` closes the bar, since it belongs to one tab's text.

## Look

- Native Fluent widgets on purpose: apps follow the system accent and light/dark mode. In Slint 1.19 the `Palette` colours are read-only; only `Palette.color-scheme` can be set (the Appearance setting does that). To change a colour you would have to write your own component.
- Layout: a sidebar (280 px by default, dragged wider or narrower by its edge: `divider.slint`, adapted from FastApiClient's, saved as `sidebar_width`) with the connection selector, a reload button, **Manage**, and the schema tree of the one connection picked (`App::side`, remembered as `last_connection`; the burger for Preferences is above). **Manage** is a menu (a `ContextMenuArea` opened by the button): Edit / Delete the connection the sidebar shows (delete asks first), and Add connection always. The query tab strip lists only the tabs of that connection (`App::visible`, `sync_tabs`; the UI's tab index is a position among them), numbered within it, and a connection always keeps one tab. To its right, the query tab strip, the toolbar (connection, database, Run, Stop, CSV), the editor over a draggable bar over the result, and a status bar. The strip is `TabItem`s in a `Flickable` with a close button each and a `+`, not the kit's `TabBar` (which lays tabs out at their own width). There is always at least one tab: closing the last one opens a fresh one. A `.po` context is the component name: `Main`, `Tree`, `Grid`, `ConnectDialog`, `ConfirmDialog`, `ApplyDialog`, `ParamsDialog`, `FindBar`, `SettingsDialog`, `About`, `AboutCard`, and `Tr` for strings built in Rust.
- **Pending edits are the one place a mistake costs data**, so the grid marks them with a symbol as well as a color: `•` and an amber bar on a changed cell, `+` on an added row, `−` and a strike through a deleted one (`ui/grid.slint`, `Family.warning|success|danger`). Nothing is written until **Apply**, which lists the SQL first; a run is refused while edits are pending (a tab with pending edits shows a dot and asks before it closes).
- **A Slint child with no `x`/`y` is centered in its parent**, not placed at 0: every bar, divider and overlay needs explicit `x: 0px; y: 0px` (a selection bar floating in the middle of a row, and a 1 px line across the middle of the status bar, both came from this). In a `HorizontalLayout` a Rectangle-based component (`GhostButton`) takes a share of the extra space unless it has `horizontal-stretch: 0`.
- The software renderer **does not rotate images** (`transform-rotation` is ignored): the tree uses two chevron files, not one turned.
- **Flatpak pointer:** the sandbox has no cursor theme, so resize cursors fell back to the arrow (found in FastApiClient). `flatpak_cursor_theme` in `main.rs` asks the settings portal for the user's theme and the manifest shares the host's icon folders (`--filesystem=xdg-data/icons:ro`, `~/.icons:ro`, `--env=XCURSOR_PATH`). Untested in a Flatpak here.
- **Grid keyboard:** a zero-size `FocusScope` (`gridkeys`) takes the keys once a cell is clicked (it does not need to cover the grid); arrows, Page Up/Down, Home/End, Ctrl+Home/End, F2/Enter, Delete (= the "Delete row" menu item), Ctrl+C. `GridColumn.x` is summed in Rust so the keyboard can scroll a column into view. A cell editor hands the keyboard back to the grid, not to the SQL editor.
- **Middle click on a tab** needed `TabItem.middle-clicked` in `controls.slint` (a TouchArea above or below the tab would take the clicks or the hover). That is a change to a kit file: add it to FastHello's copy (the master) and bump its version before copying to other apps.
- **Never replace a model whose rows are clicked.** Assigning a new model (`ui.set_tree(model(rows))`) makes Slint rebuild every row's widgets, and a `TouchArea` rebuilt between the two clicks of a double-click never sees the first one, so `double-clicked` never fired. The tree keeps one `VecModel` for the whole run and `sync_rows` changes only the rows that differ.
- **A `ContextMenuArea` must be after (above) the `TouchArea` of the same row.** Under one, the `TouchArea` takes every button and the right click never reaches the menu. Above it, the menu takes only the right button and clicks and double clicks still pass down (`tree.slint`, `grid.slint`).
- `Dialog` swallows Tab to keep focus off the widgets behind the overlay (`trap-tab`), which also stops Tab moving between fields: `ConnectDialog` sets `trap-tab: false`.
- A cell editor must commit only if the person typed (`touched`), or opening a NULL cell and clicking away turns it into an empty string. It must hand the keyboard back (`edit-finished`) when it closes.
- **A password just typed goes to the new session directly** (`App::typed_passwords`, `Session::open(.., password)`): the keyring write runs on another thread at the same moment, so a session that asked the keyring would usually connect with no password. The map is memory only and is also what keeps a desktop with no keyring usable.
- Connection tests reuse a saved password only for the same server and account. Changing the endpoint or removing its password gives the connection a fresh ID, and keyring changes are queued only after settings reach disk. Changing connection settings invalidates outstanding query and Apply replies.
- A session reconnects before a job when `Driver::ping` fails (a server closes idle connections; a connection that failed once gets another try). The keyring warning is shown once per run.
- MySQL connections use socket read and write timeouts through authentication and session setup. Clear both on the active socket afterward so a long query can finish. The separate cancellation connection keeps them.
- Filtering tables queues one schema lookup at a time. Clearing the filter stops scheduling lookups, and explicit table loads and completion can run between filter requests.
- The editor is the shared one: the `code-edit` and `code-edit-slint` crates from the FastCodeEdit repo (`../FastCodeEdit`; its README says how an app uses them, FastEdit's AGENTS.md says why the surface works as it does), wired by hand: each tab owns a `code_edit::editor::Editor`, `show_editor` pushes its `frame` into `@code-edit/editor.slint`, keys go through `code_edit_slint::keys::handle_key`. The grammar comes from the file name `query.sql`. The suggestion list is the surface's, with one icon per category (`kind-icons`). A change in FastCodeEdit can break this app: build and test it. It is a `git` + `tag` dependency (two entries in `crates/app/Cargo.toml`, one in `crates/core/Cargo.toml`, and the same tag in `flatpak/cargo-config.toml`: change them together). `.cargo/config.toml` in this folder (not in git: `.git/info/exclude`; CI never sees it) patches both crates to `../FastCodeEdit` for local work. After a new tag run `cargo update -p code-edit -p code-edit-slint` with that file moved aside, so `Cargo.lock` names the git source. (For why the surface works as it does: only the rows in view are Slint `Text`, Rust owns the text, caret and selection, a hidden 1 px `TextInput` takes the keyboard.) It needs a monospace font; `main.rs` asks `fc-match monospace`. Wrapping is on (no horizontal scroll). The right-click menu (`Format SQL`, the app's own `ContextMenuArea`, `custom-menu`, with Cut, Copy, Paste and Select all) formats the selection or the statement under the caret with `sql::format` (the `sqlformat` crate) as one undo step. Window-wide shortcuts are taken in `main.slint`'s `capture-key-pressed` and go to `app_key` in Rust, and only while no dialog is open (`any-dialog`).
- `LANGUAGE` (often `en_US` on a dev machine) beats `LANG`: to check a translation run the script with `LC_ALL=pt_BR.UTF-8 LANGUAGE=`. Snapshots are 1100x700 (the default window); put `theme = "light"` in a `settings.toml` under a scratch `XDG_DATA_HOME` to see the light theme.

## Dialogs

- Dialogs are in-window overlays (the last children of `Main`), not second windows: closing Main always ends the app and `scripts/ui-snapshot.sh` can capture them (`FASTDB_PAGE=completion|history|settings|about|connect|apply|confirm|rename|params`). They share one shell, `component Dialog` in `ui/dialogs.slint` (dim background, Esc, Tab trap, card capped to the window height); a new dialog inherits it and puts its content inside. `SettingsDialog` (burger button in the sidebar header) holds Appearance and Language plus an About button; `About` opens from it and closing About returns to Settings (re-creating Settings gives its keys focus back, so Esc keeps working). The About version comes from `CARGO_PKG_VERSION`, the Website button opens `CARGO_PKG_REPOSITORY` with `xdg-open`. A `ScrollView` does not report its content's height, hence the explicit `preferred-height` in the settings card.
- `CellDialog`: a cell with more than `BIG_CELL` (80) characters or a line break is edited in a text box of its own, because the in-grid `LineEdit` is one line and would drop the breaks. The grid asks Rust through `edit-start(row, col) -> bool` (true = Rust opened the dialog); Save goes through the normal `cell-edited`. A dialog whose text box takes the keyboard sets `focus-keys: false` on the shell and handles Esc itself.
- `ConnectDialog` (add or edit a connection; Test connects on a thread and reports in the dialog), `ConfirmDialog` (a red button next to Cancel for something lost, or `info`: a message with only OK, used for server errors that must not vanish, such as a failed Apply) and `ApplyDialog` (the generated SQL, read-only). Whoever closes a dialog hands the focus back with `editor.focus-editor()`, or the next keys go nowhere. What the confirm dialog is for is `App::confirm` (`Confirm::DeleteConnection|CloseTab|Info`).
- Theme and language are saved the moment they change (`theme-changed` / `language-changed`, skipped when the value equals the stored one so start-up never writes); window size only on a normal exit. An unknown locale falls back to the English source strings (`select_language` in `main.rs`).

## Translations

- UI strings use `@tr()`; strings built in Rust go through the `Tr` global in `ui/main.slint`. Never `format!` user-visible text in Rust.
- `.po` files are generated by `dev/gen_po.py` (edit its table, run it, commit both). Slint's gettext context is the component name (`Main`, `Tr`). A new `@tr` string needs an entry in every language. A string with a count needs its own singular string for `n == 1` ("1 connection", not "1 connections"), with its own entry.
- Language = `settings.language` (`""` = system locale).
- Appearance = `settings.theme` (`""` = follow the system, `"light"`, `"dark"`). The Appearance box sets `Palette.color-scheme` in the `.slint` (`unknown` hands it back to the desktop). `THEMES` and `theme_index` in `crates/app/src/main.rs` keep the order of that list, and a test checks they agree. `Family.dark` reads the drawn background, so it stays right in every state.

## Conventions

- Rust 2024, `rustfmt` max_width 120, clippy `-D warnings`. Comments explain *why*, not what.
- Settings are serde TOML with `#[serde(default)]`; add a unit test for each new option so old files keep loading.
- Settings path: `$XDG_DATA_HOME/FastDB/settings.toml`.
- Update `README.md` when behaviour changes, and this file when you learn something non-obvious.

## Testing

- `cargo test`. Manual harnesses (if any) go in `dev/`, must never capture the whole screen, and must never click or type at hard-coded coordinates.
- Never `pkill -f` with a pattern that appears in your own command line; kill by PID.

### Verifying UI changes

- After any Slint UI change, run `scripts/ui-snapshot.sh <page>` and read the PNGs (empty, single, many) before saying the change is done. It uses a private Xvfb and canned data, so it never reads or changes the real system.
- Specifically check: rows don't stretch when a list has 1 item, badges and buttons are right-aligned, icons are sharp, items with no icon get a placeholder so headers stay aligned, vertical gaps between rows of one kind are even, counts read right at 1 ("1 items"), a name already in a header is not repeated in every row under it, text is selectable as a block, and empty or error states (e.g. "nothing found") don't throw errors.
- Controls in a row are the same height (32 px); tabs, search boxes and dialog cards use the kit's components (`TabBar`, `SearchBox`, the card in `docs/UI-STYLE.md`).
- If you can't launch it (e.g. the flow needs pkexec or a live X11 session), say so explicitly and list what I should test manually.

## GitHub flow and releases

Work on branches, PRs to `master`. CI: `ci.yml` (fmt, clippy, tests, MSRV, metainfo/desktop validation), `appimage.yml` (AppImage on every push/PR; on a `v*` tag it attaches to the release), `flatpak.yml` (bundle on every push/PR; on a `v*` tag it also publishes the signed remote and the landing page to GitHub Pages, then attaches the bundle), `virustotal.yml` (scans the AppImage and the Flatpak after their workflows; needs the `VIRUSTOTAL_API_KEY` secret). `RELEASING.md` has the one-time setup and the steps. Never commit or push on the owner's behalf.

Release gotchas (each one broke a first release):

- Bump the version in `Cargo.toml`, then run `cargo check` and commit `Cargo.lock`: CI uses `--locked`, so a stale lock fails every job.
- The metainfo needs a `<release version="X">` for the tag, or `flatpak.yml` fails.
- `appimagetool` builds `.DirIcon` from a PNG at the AppDir root, not from the SVG. The icon must follow `docs/ICON-STYLE.md` (the same tile shape for every Fast app, flat colors only). Regenerate `packaging/io.github.evandro777.FastDB.png` when the SVG changes: `convert -background none -density 384 packaging/io.github.evandro777.FastDB.svg -resize 256x256 packaging/io.github.evandro777.FastDB.png`.
- The first tag needs the one-time setup in `RELEASING.md`: the signing key and its secret, Pages, and the `v*` tag rule on the `github-pages` environment.

## Flatpak

App id `io.github.evandro777.FastDB`; `flatpak/build.sh --devel` installs `...FastDB.Devel` next to a release. Needs `flatpak-builder` and `org.freedesktop.Sdk//26.08` + `org.freedesktop.Sdk.Extension.rust-stable//26.08`. The runtime version `26.08` appears in five places (the manifest, the container image tag, the rust-stable install and its `GITHUB_PATH` line in `flatpak.yml`, and the header of `flatpak/build.sh`): bump them together.

- Auto-update = our own signed OSTree remote on GitHub Pages (`flatpak.yml`: `bundle` → `pages` → `release`), deployed on `v*` tags only. Every deploy replaces the whole site, so never deploy Pages from another trigger. The public key is `flatpak/signing-key.b64` (base64 of the binary export, made by `flatpak/new-signing-key.sh`; the template ships none); the private half is the secret `FLATPAK_GPG_PRIVATE_KEY`. See `docs/FLATPAK-SIGNING.md`.
- Keep `finish-args` minimal (the manifest says how for X11-only apps and trays). The build vendors crates (`cargo vendor`), so `flatpak/vendor` must not be in the manifest's `skip:`.
- Patterns to copy when an app needs them (FastClipboard has each one working): inside the sandbox `FLATPAK_ID` is set. A single-instance Unix socket must live in `$XDG_RUNTIME_DIR/app/$FLATPAK_ID/`, the only directory shared between `flatpak run`s. A ksni tray needs `.disable_dbus_name(true)` there. Start at login must go through the Background portal (`org.freedesktop.portal.Background.RequestBackground`, blocking, so from a thread), not a file in `~/.config`. A host command (for example `tesseract`) is reachable only through `flatpak-spawn --host`, which needs the user's own opt-in `flatpak override --talk-name=org.freedesktop.Flatpak`: never put that in the manifest.
- **Flathub policy:** manifests must NOT contain AI-generated content and AI must not open the submission PR. Do not write a Flathub manifest or submission text for the owner; `docs/FLATHUB.md` explains the process.

## Open items

- Screenshots for the README, the metainfo and the landing page come from `scripts/docs-screenshots.sh` (`docs/screenshots/<page>-light|dark.png`): re-run it after a visible UI change and commit the PNGs.
- **Live servers:** `crates/core/tests/mysql_live.rs` runs the MySQL/MariaDB driver against a real server (`#[ignore]`; the doc comment at its top has the `docker run` line and the `FASTDB_TEST_MYSQL=host:port:user:password` variable). It passed against MySQL 8.4.5 and MariaDB 11.4.8: connect, catalog and primary keys, matched-row counts, apply and its rollback, Unicode, a default-valued insert, and `KILL QUERY` on `SELECT SLEEP(30)`. The suite, with the `sql_mode` test, passed again on `mariadb:lts` and `mysql:8.4.5`; run it with `--test-threads=1`, since it changes global settings. The window was also driven by hand-written `xdotool` steps against MariaDB (connection dialog with Test and Save, tree, double-click browse, cell edit, delete, add row, Apply, right-click menus); those scripts were throwaway and are not in the repo, because a committed harness must not click at hard-coded coordinates.
- The keyring has an ignored round-trip test (`cargo test -p fastdb-core -- --ignored keyring`) that needs a running Secret Service. It passed on the host and inside the installed Flatpak (secret portal): copy the test binary under `$HOME` and run it with `flatpak run --filesystem=<dir>:ro --command=<dir>/<bin> io.github.evandro777.FastDB --ignored keyring_round_trip`.
- **Keep `oo7` at 0.6** (zbus 5). 0.7 uses zbus 6 (seen with 6.3.0; 6.6.0 still pipelines in its source), which sends the whole D-Bus handshake in one write; behind Flatpak's `xdg-dbus-proxy` 0.1.5 every keyring call failed with "Unexpected EOF during handshake", while the host worked. Run the Flatpak keyring test before upgrading.
- Not tested with real input: CSV export and the SQLite file chooser (`rfd` portal), Edit and Delete connection, closing a tab with pending edits (Ctrl+W), F5, and the sidebar and tabs at many entries.
- Binary data is shown, copied and exported as `0x…` hex (`db::hex`; in MySQL only when the bytes are not UTF-8) and its column is locked in the grid (`TableRef::locked`). A binary or NULL primary key makes the result read-only. The grid draws only the first 500 characters of a cell.
- Flatpak: `--share=network` is in the manifest for the servers. A SQLite file picked through the portal may open read-only when SQLite needs a journal next to it; the owner may need `flatpak override --user --filesystem=home`. Untested.
- MySQL/MariaDB connections are plain TCP (no TLS): see `shortcut:` in `db/mysql.rs`.
- Saving a changed connection rolls back its tabs' open transactions without asking (`connections.rs`).
- Possible follow-ups: paging, refresh of the tree after DDL, run a selection that contains `DELIMITER`.


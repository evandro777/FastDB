# <img src="packaging/io.github.evandro777.FastDB.svg" width="36" height="36" alt=""> FastDB

[![CI](https://github.com/evandro777/FastDB/actions/workflows/ci.yml/badge.svg)](https://github.com/evandro777/FastDB/actions/workflows/ci.yml)
[![Flatpak](https://github.com/evandro777/FastDB/actions/workflows/flatpak.yml/badge.svg)](https://github.com/evandro777/FastDB/actions/workflows/flatpak.yml)
[![AppImage](https://github.com/evandro777/FastDB/actions/workflows/appimage.yml/badge.svg)](https://github.com/evandro777/FastDB/actions/workflows/appimage.yml)
[![VirusTotal](https://github.com/evandro777/FastDB/actions/workflows/virustotal.yml/badge.svg)](https://github.com/evandro777/FastDB/actions/workflows/virustotal.yml)
[![Release](https://img.shields.io/github/v/release/evandro777/FastDB)](https://github.com/evandro777/FastDB/releases/latest)
[![made-for-linux](https://img.shields.io/badge/Linux-1f425f?logo=linux)](https://www.linux.org/)
[![License: GPL-3.0](https://img.shields.io/badge/license-GPL--3.0-orange)](https://opensource.org/licenses/GPL-3.0)

A light database client for MariaDB, MySQL and SQLite, with query tabs and an SQL editor with syntax colors. Built with Rust + [Slint](https://slint.dev) (software renderer, no GL), so it starts fast and stays small.

Page: <https://evandro777.github.io/FastDB/>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/main-dark.png">
  <img src="docs/screenshots/main-light.png" width="720" alt="FastDB: the schema tree on the left, query tabs, an SQL editor and a result grid where changed, added and deleted rows are marked">
</picture>

## Features

- Connections: MariaDB, MySQL and SQLite files (an existing file: FastDB does not create one). Pick the one to look at in the selector at the top of the sidebar, which shows one connection at a time (and opens on the last one you used). The **⋯** button is a menu to edit or delete the connection shown, or add another; the query tabs shown are those of that connection; **Test connection** tries a connection before you save it. Passwords are kept in the system keyring (GNOME Keyring, KWallet, or the secret portal in a Flatpak), never in `settings.toml`.
- Schema tree: the databases of the picked connection and their tables. Double-click a table to open or return to its results. Use **Refresh rows** in the browse tab to reload the table. The button beside the connection selector reloads the schema list. Drag the edge of the sidebar to resize it (double-click the edge for the default width).
    - **Filter tables** searches table names across the selected connection. Clearing it stops further filter lookups and returns to the usual tree. Hover a clipped name to see the full name.
- Query tabs: each tab has its own editor, connection, database and result, and its own database session, so a slow query in one tab never blocks another. The next start restores the selected connection and the text and custom names of open tabs.
    - Hover a tab to see its full name and status. A clock marks a running query, and an amber dot marks changes waiting to be applied.
    - Ctrl+N or Ctrl+T opens a tab; double-click or right-click one to rename it. The history button beside **+** lists tabs closed this session, and Ctrl+Shift+T reopens the last one. Ctrl+W (or a middle click on the tab) closes it (asking first if it has text or a transaction open); press Enter to confirm. Ctrl+Tab / Ctrl+Shift+Tab step through tabs.
    - **Ctrl+Enter** (or F5) runs the statement under the cursor (after its `;`, still on the same line, that is the one that just ended), or the selected text; in a text-area dialog it activates **Save** or **Apply**. **Ctrl+Shift+Enter** runs every statement. An `UPDATE` or `DELETE` without an outer `WHERE` asks for confirmation. **Esc** (or **Stop**) interrupts a running query (with the find bar open, the first Esc only closes it).
    - Right-click in the editor and choose **Format SQL** to lay out the selected text, or the statement under the cursor (Ctrl+Z undoes it). The new layout is used only if every word, quoted text and comment comes out unchanged, apart from upper-case keywords (a plain `/* */` comment may be indented again). Otherwise, and for a `b'…'` value, an `@@variable` or an unclosed quote, the statement is left as it is and the status bar says so.
    - **Ctrl+F** finds in the tab's text (Enter / Shift+Enter step through the matches), **Ctrl+H** also replaces, one match or all (**Replace all** is one Ctrl+Z). Upper and lower case match each other (for plain letters; `é` does not find `É`). **Esc** closes the bar.
    - A `:name` in a statement (outside quotes and comments) asks for its value before running, once per name. The value is written into the SQL **exactly as typed**, so put quotes around text (`'Ana'`); `NULL`, numbers and expressions such as `NOW()` go in as they are. The last value of each name is offered again until you quit.
    - A script shows the result of its last query that returned rows; an error names the statement that failed.
    - **Go to statement** selects the statement that failed. If the editor has since changed, **Show failed SQL** opens the executed text. The toolbar and tab mark open transactions, and **List query tabs** appears when tabs overflow the strip.
    - The editor gutter marks the statement **Run** will execute. With a selection, the button becomes **Run selection**. **Run script** executes the entire editor text. While running, **Stop** takes the place of **Run** and the previous result stays visible.
    - To run a `CREATE TRIGGER`, `PROCEDURE`, `FUNCTION` or `EVENT`, select that statement alone. From the first one on, nothing in a script runs unselected, because a line of its body could be taken for a statement. `DELIMITER` is not understood: leave those lines out of the selection.
    - **Stop** also interrupts **Apply**: nothing is written.
- Details: MySQL and MariaDB sessions start with autocommit on, and with `\` as an escape inside strings (`NO_BACKSLASH_ESCAPES` is turned off), whatever the server's default. The connection dialog can **Remove saved password**. Binary values are shown, copied and exported as `0x…` hex. A CSV export of a cut result says so. In the long-text cell window, once the text has changed only **Save** or **Cancel** close it. In the editor, lines over 10 000 bytes are not colored. On MySQL and MariaDB a `/*! … */` comment is run, as the server does, and "rows affected" counts the rows an `UPDATE` matched, also those it left as they were. Connection setup limits TCP connect and handshake reads and writes to 10 seconds per operation. Queries have no such timeout. Deleting a connection also closes its query tabs, and their text is lost. A CSV export replaces an existing file only once the new one is complete.
- SQL editor: syntax colors, undo and redo, soft wrap, and scripts of thousands of lines without lag. Smart completion offers tables, fields, common SQL keywords and built-in functions as you type; press Ctrl+Space to open it on demand. Alt+click adds a caret and Ctrl+/ comments the selected lines. A bar between the editor and the result can be dragged.
- Result grid: rows, `NULL` shown apart from an empty value, numbers right-aligned. A query shows up to 10 000 rows, and a table opened from the tree up to 1 000. Both also cap stored results at about 100 MB, including empty cells and row storage. The status bar says when more were cut.
    - Exporting to a symbolic link replaces its target. If the target is missing, the export reports an error and preserves the link.
    - The display cap leaves database execution intact. MySQL and MariaDB finish reading capped results, and SQLite completes writes that return rows. Use **Stop** to cancel a running query. The database picker is disabled while its tab is running.
- Keyboard in the grid: click a cell, then the arrow keys move between cells, Page Up and Page Down by a screenful, Home and End to the first and last column, Ctrl+Home and Ctrl+End to the first and last row, **F2** (or Enter) edits the cell, Ctrl+C copies it, **Delete** marks the row for deletion (applied only on Apply).
- Edit rows: in a table opened from the tree, or in a plain `SELECT … FROM one_table [WHERE|ORDER BY|LIMIT …]` you typed (no join, grouping, `DISTINCT`, alias, union, function that sums up rows such as `COUNT` or `MAX` among the selected items or in `ORDER BY`, on MySQL and MariaDB no `/*! */` comment, and on SQLite no `\` or `[`), when the table has a primary key and the query selects all of it, double-click a cell to edit it (a long or multi-line value opens in a text window instead of the one-line box), right-click for **Set to NULL** or **Delete row**, **Add row** to insert. In a typed query only bare columns of the table can be edited; computed values and aliases stay locked, and so does a column showing binary data. Tables whose engine cannot undo a change (MyISAM, Aria, MEMORY) are read-only, and so is a SQLite table whose primary key has no declared type (or `ANY` or `BLOB`). A value still being typed is kept as a pending change if you run, switch tabs or apply. Changed cells, added rows and deleted rows are marked (with a symbol as well as a color), and **Apply** first lists the SQL, then runs it all in one transaction or not at all. Apply is refused while the tab has a transaction of its own open, and closing the window with changes not applied, a transaction open, or a query running, asks first. Saving a changed connection reconnects its tabs without asking, which undoes their open transactions.
- Results: the strip above the grid shows how many rows were returned, how long the query took, and why the result is read-only when editing is unavailable. Drag a column header’s right edge to resize it, or double-click the edge to fit its contents. **Export CSV** saves the result.
    - Row numbers stay visible while you scroll sideways. New rows show **Default** in untouched cells and **NULL** where you explicitly set a null value. **Apply…** names the target table and counts updates, deletions, and inserts before showing the SQL. **Discard changes** asks before clearing pending edits.
    - Right-click a cell and choose **View full value** to read or copy the entire value. Double-clicking a read-only cell also opens the viewer. A lock in a column header marks a column that cannot be edited.
    - **Revert cell** undoes one staged cell edit. **Restore row** removes a staged deletion and keeps that row’s other staged changes. The results strip names a browsed table and can show the SQL that produced the displayed rows.
    - Apply checks that the original table values shown in the result still match. If a row changed or disappeared, the whole batch rolls back and the staged changes stay visible. Results with NULL or binary keys are read-only.
    - MySQL and MariaDB temporary tables are read-only in the grid. If the session drops or the table no longer supports rollback, run the query again before applying edits. FastDB reports when the commit outcome is unknown so you can check the current rows before retrying. Long values are shortened in the Apply preview.
    - Drag the grip between the editor and results to resize the panes. Double-click it, or focus it and press Enter, to restore the default split. Up and Down resize it from the keyboard.
- Preferences: Appearance (System, Light or Dark) Language (System, English or Português) and Indentation (2 or 4 spaces, default 4: the editor's Tab key and Format SQL), all remembered.
- One window: a second start raises the running one. Settings are written safely (private files, atomic writes, a damaged file is kept as a backup).
    - If settings or query tabs cannot be saved, the window shows the error and retries automatically. Closing the window after a failed save asks before discarding unsaved settings or query text.
    - If FastDB cannot back up settings it could not load, saving stays disabled until you resolve the error and restart. This preserves the original file.
    - Deleting a connection or converting it to SQLite removes its saved password after the settings write succeeds.
    - Changing the server, port, or user requires a new password or an explicit choice to connect without one. A test result clears when connection details change.
    - Closed-tab history keeps up to 20 tabs and 16 MiB of SQL text. Deleting a connection also clears its closed-tab history.
- Packaging: Flatpak with its own signed auto-update remote, an AppImage with delta updates, and CI.

### Not there yet

- Other databases (PostgreSQL, SQL Server...). The engine code is behind one small interface, `Driver` in `crates/core/src/db/mod.rs`, so each is one new file.
- TLS for MySQL and MariaDB: the connection is plain TCP, fine on localhost or a trusted network.
- Paging of big results, `DELIMITER` in scripts, and view, procedure or index editing.

## Install

### Flatpak

#### Install from file (no updates)

A `.flatpak` file downloaded from Releases is a one-off install (will not auto update). To get automatic updates, go to [Install with automatic updates](#install-with-automatic-updates).

Download `FastDB-<version>-x86_64.flatpak` from [Releases](https://github.com/evandro777/FastDB/releases), then execute:

```bash
flatpak install --user ~/Downloads/FastDB-<version>-x86_64.flatpak
```

#### Install with automatic updates

This app is not in Flathub yet. You need to add this repository as a remote. Every release is also published as a Flatpak remote, so `flatpak update` (or your software centre) keeps the app updated.

```bash
flatpak remote-add --system --if-not-exists fastdb https://evandro777.github.io/FastDB/fastdb.flatpakrepo
flatpak install --system fastdb io.github.evandro777.FastDB
```

**`--system` vs `--user` matters for updates.** Linux Mint's Update Manager (and probably other software centres) only looks at *system-wide* Flatpaks; With `--user`, update by hand: `flatpak update --user`.

The remote is GPG-signed (system-wide installs refuse unsigned remotes), but the key lives in this same repository. It needs the Flathub remote for the runtime (`flatpak remote-add --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo`, with `--system` or `--user` to match).

### AppImage (with delta updates)

Download `FastDB-<version>-x86_64.AppImage` from [Releases](https://github.com/evandro777/FastDB/releases), then execute:

```bash
sudo chmod +x ~/Downloads/FastDB-<version>-x86_64.AppImage
~/Downloads/FastDB-<version>-x86_64.AppImage
```

It uses the fontconfig, xkbcommon and X11 libraries already on your system.

The AppImage does not update itself, but it has update information built in, so a tool such as [AppImageUpdate](https://github.com/AppImageCommunity/AppImageUpdate) (`appimageupdatetool FastDB-*.AppImage`), [Gear Lever](https://github.com/mijorus/gearlever) or [AppManager](https://github.com/kem-a/AppManager) downloads only the changed parts of the next release.


## Other Fast apps

With the same look and the same light, fast approach:

- [FastApiClient](https://github.com/evandro777/FastApiClient): REST API client.
- [FastCheckup](https://github.com/evandro777/FastCheckup): inspect your Linux system and act on each finding.
- [FastClipboard](https://github.com/evandro777/FastClipboard): clipboard history.
- [FastClock](https://github.com/evandro777/FastClock): alarm, timer, stopwatch and Pomodoro.
- [FastMoji](https://github.com/evandro777/FastMoji): popup emoji picker.
- [FastProcMan](https://github.com/evandro777/FastProcMan): process manager.
- [FastSync](https://github.com/evandro777/FastSync): two-way cloud folder sync.

## Build & Configurations

[Build and configurations information](BUILD.md)

## Contributing and releases

See [`CONTRIBUTING.md`](CONTRIBUTING.md) to build, test and send a change, and [`RELEASING.md`](RELEASING.md) for how a release is cut. CI (format, clippy, tests, MSRV, packaging checks, and the AppImage and Flatpak builds) runs on every pull request.

## License

GPL-3.0-or-later. See [`LICENSE`](LICENSE).

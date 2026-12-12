# Build

## How it is built

- **Rust + Slint** with the winit backend and the **software renderer** (no GPU/GL context, which is where most of the memory of a toolkit app goes).
- **`crates/core`** has the logic with no UI code, so a CLI could reuse it: settings, the database drivers (`db/`: SQLite through `rusqlite` with SQLite built in, MySQL and MariaDB through `mysql`), statement splitting (`sql.rs`), the edit-to-SQL builder (`db/edits.rs`), CSV and the keyring (`secrets.rs`, `oo7`). **`crates/app`** is the Slint UI and `main.rs`. The SQL editor is FastEdit's `code-edit` and `code-edit-slint` crates, so [FastEdit](https://github.com/evandro777/FastEdit) must be checked out beside this folder.
- **No async runtime.** Every query tab has its own thread and database session; results are handed to the UI thread with `slint::invoke_from_event_loop`.

More detail for contributors is in [`AGENTS.md`](AGENTS.md).

## First build

Install a Rust toolchain and the libraries it links.

Debian/Ubuntu/Mint:

```bash
sudo apt install libfontconfig-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-dev libxcb1-dev rustup
rustup default stable
```

## How to run

```bash
cargo run --profile fast         # quick iteration build (no LTO)
cargo build --release            # thin LTO
cargo test
```

## From a release (Flatpak bundle)

Download `FastDB-<version>-x86_64.flatpak` from the [Releases](https://github.com/evandro777/FastDB/releases) page, then:

```bash
flatpak install --user ./FastDB-<version>-x86_64.flatpak
flatpak run io.github.evandro777.FastDB
```

For automatic updates use the Flatpak remote described in the [README](README.md#install) instead.

## Build the Flatpak yourself

App id: `io.github.evandro777.FastDB`.

```bash
sudo apt install flatpak-builder
flatpak install --user flathub org.freedesktop.Sdk//26.08 org.freedesktop.Sdk.Extension.rust-stable//26.08
flatpak/build.sh --devel      # installs io.github.evandro777.FastDB.Devel next to a release
flatpak run io.github.evandro777.FastDB.Devel
```

`flatpak/build.sh` without `--devel` builds the real id; `--bundle` also writes `flatpak/fastdb.flatpak`. Crates are vendored
into `flatpak/vendor` (git-ignored) because the sandboxed build has no network, and the build tree goes to
`~/.cache/fastdb-flatpak` (set `FASTDB_FLATPAK_CACHE` to move it), so it stays out of the repository. The sandbox only gets the
sockets listed in `finish-args` of the manifest. Settings live in `~/.var/app/io.github.evandro777.FastDB/data/FastDB/`.

How the signed remote is built on GitHub, and how to make its key: [`docs/FLATPAK-SIGNING.md`](docs/FLATPAK-SIGNING.md).

## Build the AppImage yourself

```bash
appimage/build.sh             # needs appimagetool on PATH; writes FastDB-<version>-x86_64.AppImage (+ .zsync)
```

## Settings and data

`$XDG_DATA_HOME/FastDB/settings.toml` (defaults to `~/.local/share/FastDB`; in the Flatpak under `~/.var/app/<app-id>/data/`):

- `language`: `""` follows the system locale; otherwise a code such as `"pt_BR"`. The Language choice in the settings dialog offers `""`, `"en"` and `"pt_BR"`, applies at once and is saved at once.
- `theme`: `""` follows the system light/dark mode; `"light"` or `"dark"` forces one. Set in the settings dialog (gear button), saved at once.
- `width`, `height`, `x`, `y`: the window size and position, saved when the app exits. The position is ignored on Wayland.
- `indent`: spaces per indent level, `2` or `4` (default `4`; anything else becomes `4`). Used by the editor's Tab / Shift+Tab and by Format SQL; set in the settings dialog, saved at once.
- `maximized`: `true` when the window was maximized on exit; it opens maximized again. `width` and `height` then keep the last normal size.
- `[[connections]]`: the saved connections, written by the Connection dialog. Each has `id`, `name`, `kind` (`"mariadb"`, `"mysql"` or `"sqlite"`), `host`, `port`, `user`, `database` (opened after connecting; empty lists them all) and `path` (the SQLite file). **The password is not here:** it lives in the system keyring, under the attributes `application = fastdb` and `connection = <id>`.
- `last_connection`: the id of the connection the sidebar showed last.
- `sidebar_width`: the sidebar's width in pixels (default `280`), saved when the app exits.
- `[[tabs]]`: the open query tabs, saved every few seconds and reopened on the next start: `conn` (a connection id, or `""`), `db`, `title` and `text`. **The query text is stored here as typed**, so do not put secrets in it.

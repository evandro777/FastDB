#!/usr/bin/env bash
# Renders pages of the app on a private Xvfb display with canned data (FASTDB_FIXTURES) and saves PNGs to
# target/ui-snapshots/<page>-<mode>.png. The real system is never scanned or changed.
# Usage: scripts/ui-snapshot.sh [page ...]   (names or numbers; default all)   MODES="empty single many" to narrow.
set -euo pipefail
cd "$(dirname "$0")/.."

# One entry per page or dialog: the name is the PNG, the value is FASTDB_PAGE (see fixtures::open_page).
declare -A PAGES=([main]=main [completion]=completion [history]=history [cell]=cell [connect]=connect [apply]=apply [confirm]=confirm [rename]=rename [settings]=settings [about]=about [find]=find [replace]=replace [params]=params)
MODES=${MODES:-"empty single many"}
# Own settings dir: the real theme, language and window size must not change what the PNGs show (set it to override).
export XDG_DATA_HOME=${XDG_DATA_HOME:-$(mktemp -d)}
OUT=target/ui-snapshots
mkdir -p "$OUT"

cargo build --quiet

# Xvfb picks a free display and reports its number, so the script can never capture someone else's screen.
DISPLAY_FILE=$(mktemp)
Xvfb -displayfd 3 -screen 0 1280x800x24 3>"$DISPLAY_FILE" >/dev/null 2>&1 &
XVFB=$!
APP=
cleanup() { [ -n "$APP" ] && kill "$APP" 2>/dev/null || true; kill "$XVFB" 2>/dev/null || true; rm -f "$DISPLAY_FILE"; }
trap cleanup EXIT
for _ in $(seq 50); do [ -s "$DISPLAY_FILE" ] && break; sleep 0.1; done
[ -s "$DISPLAY_FILE" ] || { echo "Xvfb did not start" >&2; exit 1; }
DISPLAY_NUM=:$(head -n1 "$DISPLAY_FILE")

[ $# -gt 0 ] && names=("$@") || names=("${!PAGES[@]}")

for name in "${names[@]}"; do
  page=${PAGES[$name]:-$name}
  for mode in $MODES; do
    DISPLAY=$DISPLAY_NUM FASTDB_FIXTURES=$mode FASTDB_PAGE=$page target/debug/fastdb >/dev/null 2>&1 &
    APP=$!
    for _ in $(seq 50); do
      DISPLAY=$DISPLAY_NUM xdotool search --name FastDB >/dev/null 2>&1 && break
      sleep 0.2
    done
    # A slow start can still be a black screen (one color): capture again, and fail rather than keep it.
    for try in $(seq 10); do
      sleep 1
      DISPLAY=$DISPLAY_NUM import -window root "$OUT/$name-$mode.png"
      [ "$(identify -format %k "$OUT/$name-$mode.png")" -gt 1 ] && break
      [ "$try" -lt 10 ] || { echo "$name-$mode: the window never drew" >&2; exit 1; }
    done
    kill "$APP" 2>/dev/null || true
    wait "$APP" 2>/dev/null || true
    APP=
    echo "$OUT/$name-$mode.png"
  done
done

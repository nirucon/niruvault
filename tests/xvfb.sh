#!/usr/bin/env bash
# The NIRUVAULT window in a private Xvfb, against a real agent and a local
# vault, with HOME and every XDG and NIRUVAULT directory in a temporary
# folder. Two "computers" share the vault; one ends up with a conflict.
# Checks: the window maps and draws its first frame, keys move through the
# list, the history, compare, keys card, resolve and every tab, the window
# survives the agent stopping and starts it again with Enter, a second start
# raises the first and exits, idle CPU stays near zero, q quits.
#
#   tests/xvfb.sh [BINDIR]     default BINDIR: target/release, else target/debug
#
# NIRUVAULT_SHOTS=DIR keeps the screenshots; NIRUVAULT_THEMES="a b" picks
# the themes (default: niru-noir niru-carl-larsson niru-forest-vigil).
# Skipped without Xvfb, xdotool or ImageMagick.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
if [ -n "${1:-}" ]; then BIN=$(cd "$1" && pwd)/niruvault
elif [ -x "$ROOT/target/release/niruvault" ]; then BIN=$ROOT/target/release/niruvault
else BIN=$ROOT/target/debug/niruvault; fi
[ -x "$BIN" ] || { echo "xvfb: no $BIN (cargo build first)"; exit 1; }
for t in Xvfb xdotool import convert; do
  command -v "$t" >/dev/null || { echo "xvfb: no $t; skipped"; exit 0; }
done
T=$(mktemp -d)
PIDS=()
own_agents() {
  # Agents the window started: only ours, found by their runtime folder.
  for d in /proc/[0-9]*; do
    [ -O "$d" ] && [ -r "$d/environ" ] || continue
    tr '\0' '\n' 2>/dev/null < "$d/environ" | grep -qx "NIRUVAULT_RUNTIME=$T/b/run" \
      && [ "$(readlink "$d/exe" 2>/dev/null)" = "$BIN" ] && echo "${d#/proc/}"
  done
  return 0
}
cleanup() {
  for p in "${PIDS[@]}" $(own_agents); do kill "$p" 2>/dev/null || :; done
  wait 2>/dev/null || :
  rm -rf "$T" 2>/dev/null || { sleep 1; rm -rf "$T"; }
}
trap cleanup EXIT
fail() {
  echo "xvfb: FAIL: $*"
  echo "--- window"; tail -20 "$T/app.log" 2>/dev/null || :
  echo "--- agent"; tail -20 "$T/agent.log" 2>/dev/null || :
  exit 1
}

mkdir -p "$T/run" "$T/cfg/niruwm" "$T/cache" "$T/data" "$T/shots" "$T/store"
chmod 700 "$T/run"
export XDG_RUNTIME_DIR=$T/run XDG_CONFIG_HOME=$T/cfg XDG_CACHE_HOME=$T/cache XDG_DATA_HOME=$T/data
unset DBUS_SESSION_BUS_ADDRESS WAYLAND_DISPLAY || :
SHOTS=${NIRUVAULT_SHOTS:-$T/shots}
mkdir -p "$SHOTS"
THEMES=${NIRUVAULT_THEMES:-niru-noir niru-carl-larsson niru-forest-vigil}

# Two computers on one vault.
host() { # NAME
  local h=$T/$1
  mkdir -p "$h/config" "$h/Music/Reaper-projects" "$h/Music/NIRUDAW" "$h/Music/Samples"
  cat > "$h/config/config.toml" <<EOF
enabled = true
server = "test"
quiet_seconds = 1
host = "$1"

[[servers]]
name = "test"
ssh = "local"
command = "$BIN serve --store '$T/store'"

[[roots]]
name = "reaper"
path = "$h/Music/Reaper-projects"
kind = "reaper"

[[roots]]
name = "nirudaw"
path = "$h/Music/NIRUDAW"
kind = "nirudaw"

[[roots]]
name = "samples"
path = "$h/Music/Samples"
kind = "library"
EOF
}
# Run as computer NAME; `exec env` so that `on ... &` gives the real PID.
on() { # NAME CMD...
  local n=$1; shift
  ( exec env HOME="$T/$n" NIRUVAULT_CONFIG="$T/$n/config" NIRUVAULT_STATE="$T/$n/state" \
    NIRUVAULT_RUNTIME="$T/$n/run" NIRUVAULT_HOST="$n" "$@" )
}
host othala
host niruxwork
A=$T/othala/Music B=$T/niruxwork/Music
mkdir -p "$A/Reaper-projects/Night Drive/Media" "$A/Reaper-projects/TFO 2027" \
  "$A/Reaper-projects/Song" "$A/NIRUDAW/Mörk natt" "$A/Samples/Kicks" "$A/Samples/Pads"
echo base > "$A/Reaper-projects/Song/Song.RPP"
head -c 300000 /dev/urandom > "$A/Reaper-projects/Song/Song.wav"
echo nd > "$A/Reaper-projects/Night Drive/Night Drive.RPP"
head -c 2000000 /dev/urandom > "$A/Reaper-projects/Night Drive/Media/Bass.wav"
head -c 900000 /dev/urandom > "$A/Reaper-projects/Night Drive/Media/Pad.wav"
echo tfo > "$A/Reaper-projects/TFO 2027/TFO 2027.RPP"
echo '{}' > "$A/NIRUDAW/Mörk natt/project.json"
head -c 50000 /dev/urandom > "$A/Samples/Kicks/k1.wav"
head -c 80000 /dev/urandom > "$A/Samples/Pads/p1.wav"
sleep 2.3
on othala "$BIN" sync >/dev/null
on niruxwork "$BIN" sync >/dev/null
# A few versions of Night Drive, then edits on both sides of Song.
for i in 1 2; do
  echo "nd $i" > "$A/Reaper-projects/Night Drive/Night Drive.RPP"
  head -c 400000 /dev/urandom > "$A/Reaper-projects/Night Drive/Media/Take $i.wav"
  sleep 2.3; on othala "$BIN" sync >/dev/null
done
on niruxwork "$BIN" sync >/dev/null
echo "othala's edit" > "$A/Reaper-projects/Song/Song.RPP"
echo "niruxwork's edit" > "$B/Reaper-projects/Song/Song.RPP"
head -c 100000 /dev/urandom > "$B/Reaper-projects/Song/Vocal.wav"
sleep 2.3
on othala "$BIN" sync >/dev/null
on niruxwork "$BIN" sync >/dev/null || :
on niruxwork "$BIN" status --json | grep -q '"conflict"' || fail "no conflict was made"

N=$((80 + $$ % 40))
while [ -e "/tmp/.X$N-lock" ]; do N=$((N + 1)); done
Xvfb ":$N" -screen 0 1600x1000x24 -nolisten tcp >/dev/null 2>&1 &
PIDS+=($!)
export DISPLAY=":$N"
for _ in $(seq 50); do xdotool getmouselocation >/dev/null 2>&1 && break; sleep 0.1; done

# The agent of niruxwork, as the window's computer.
env HOME="$T/niruxwork" NIRUVAULT_CONFIG="$T/niruxwork/config" NIRUVAULT_STATE="$T/niruxwork/state" \
  NIRUVAULT_RUNTIME="$T/niruxwork/run" NIRUVAULT_HOST=niruxwork "$BIN" agent >"$T/agent.log" 2>&1 &
AGENT=$!
PIDS+=($AGENT)
for _ in $(seq 100); do [ -S "$T/niruxwork/run/agent.sock" ] && break; sleep 0.1; done
[ -S "$T/niruxwork/run/agent.sock" ] || fail "the agent did not start"
# Rename so own_agents finds the window-started agent by folder.
ln -s "$T/niruxwork" "$T/b"

WIN=
APP=
start_window() {
  env HOME="$T/niruxwork" NIRUVAULT_CONFIG="$T/niruxwork/config" NIRUVAULT_STATE="$T/niruxwork/state" \
    NIRUVAULT_RUNTIME="$T/b/run" NIRUVAULT_HOST=niruxwork NIRUVAULT_TIMING=1 "$BIN" gui >"$T/app.log" 2>&1 &
  APP=$!
  PIDS+=($APP)
  WIN=
  for _ in $(seq 100); do
    WIN=$(xdotool search --onlyvisible --class niruvault 2>/dev/null | head -1 || :)
    [ -n "$WIN" ] && grep -q "first frame" "$T/app.log" && break
    sleep 0.05
  done
  [ -n "$WIN" ] || fail "no window"
  grep -o "first frame.*" "$T/app.log" | head -1 | sed "s/^/xvfb: $THEME: /"
  xdotool windowfocus --sync "$WIN" 2>/dev/null || :
  sleep 0.6
}
key() { xdotool key "$@"; sleep 0.35; }
shot() { import -window root "$SHOTS/$THEME-$1.png"; }
alive() { kill -0 "$APP" 2>/dev/null || fail "the window died ($1)"; }

first=1
LAST=${THEMES##* }
for THEME in $THEMES; do
  printf 'theme = "%s"\n' "$THEME" > "$T/cfg/niruwm/config.toml"
  start_window
  shot 1-projects
  if [ $first = 1 ]; then
    # A second start raises the first window and exits at once.
    timeout 5 env NIRUVAULT_RUNTIME="$T/b/run" "$BIN" gui || fail "the second start did not exit"
    [ "$(xdotool search --onlyvisible --class niruvault | wc -l)" -le 1 ] || fail "a second window opened"
    # Idle: nothing changes, nothing runs.
    sleep 1
    t0=$(awk '{print $14+$15}' "/proc/$APP/stat")
    sleep 5
    t1=$(awk '{print $14+$15}' "/proc/$APP/stat")
    echo "xvfb: idle CPU over 5 s: $((t1 - t0)) ticks ($(getconf CLK_TCK)/s)"
    [ $((t1 - t0)) -le 5 ] || fail "the window is busy while idle"
  fi
  # The conflict project and its choice.
  key Home
  key Down
  shot 2-conflict
  key Return
  sleep 0.6
  shot 3-history
  key Down
  key c
  sleep 0.8
  shot 4-compare
  key Tab
  key question
  shot 5-keys
  key Escape
  key F2
  sleep 0.8
  shot 6-server
  key F3
  shot 7-messages
  key F4
  shot 8-settings
  key F1
  key slash
  xdotool type --delay 60 "song"; sleep 0.3
  shot 9-filter
  key Escape
  alive keys
  if [ "$THEME" = "$LAST" ]; then
    # Resolve the conflict: Take theirs, with a confirm.
    key F1
    key Home
    key Down
    key 2
    shot a-confirm
    key Return
    for _ in $(seq 60); do grep -q '"conflict"' <(on niruxwork env NIRUVAULT_RUNTIME="$T/b/run" "$BIN" status --json) || break; sleep 0.25; done
    sleep 0.5
    shot b-resolved
    key Return
    # The agent goes away; Enter starts it again from the window.
    kill "$AGENT"; wait "$AGENT" 2>/dev/null || :
    sleep 1; shot c-waiting
    sleep 12.5
    shot d-no-agent
    alive "agent gone"
    key Return
    for _ in $(seq 60); do [ -S "$T/b/run/agent.sock" ] && break; sleep 0.25; done
    sleep 1.5
    shot e-agent-back
    [ -n "$(own_agents)" ] || fail "Enter did not start the agent"
  fi
  if [ $first = 1 ]; then
    # The bar's way in: `window --project ID` shows that project in the open window.
    timeout 5 env NIRUVAULT_RUNTIME="$T/b/run" "$BIN" window --project "reaper/TFO 2027" || fail "window --project did not exit"
    sleep 0.6
    shot c-project-request
  fi
  alive end
  key q
  for _ in $(seq 40); do kill -0 "$APP" 2>/dev/null || break; sleep 0.05; done
  kill -0 "$APP" 2>/dev/null && fail "q did not quit"
  first=0
done
echo "xvfb: ok ($(ls "$SHOTS" | wc -l) screenshots in $SHOTS)"

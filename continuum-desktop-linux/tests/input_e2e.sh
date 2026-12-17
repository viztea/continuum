#!/bin/sh
# End-to-end input test for the Linux app, without touching your desktop:
# a nested, virtual KWin on its own session bus runs the app full screen,
# streaming a test-pattern host that logs the input it receives; libei
# input (examples/eis_inject.rs, through KWin's EIS interface) is typed
# into the app, and the host's log must show the matching wire events.
#
#   cargo build --release -p continuum-desktop-linux -p continuum-host
#   cargo build -p continuum-host --example eis_inject
#   continuum-desktop-linux/tests/input_e2e.sh
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
out=$(mktemp -d)
# Everything, the nested KWins included (they save their settings, output
# layout and shortcuts on exit), keeps its files in $out, not in yours.
export XDG_CONFIG_HOME="$out/home/config" XDG_DATA_HOME="$out/home/data" \
  XDG_STATE_HOME="$out/home/state" XDG_CACHE_HOME="$out/home/cache"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME"
export out root

dbus-run-session -- sh -c '
  kwin_wayland --virtual --socket continuum-e2e --width 1280 --height 800 \
    --no-lockscreen --no-global-shortcuts --no-kactivities > "$out/kwin.log" 2>&1 &
  kwin=$!
  for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/continuum-e2e" ] && break; sleep 0.1; done
  RUST_LOG=info,continuum_host::input=debug "$root/target/release/continuum-host" \
    --source testpattern --trust-any --no-mdns --no-audio --no-clipboard \
    --bind 127.0.0.1:9879 > "$out/host.log" 2>&1 &
  host=$!
  sleep 1
  WAYLAND_DISPLAY=continuum-e2e XDG_CONFIG_HOME="$out/cfg" CONTINUUM_FULLSCREEN=1 \
    "$root/target/release/continuum" 127.0.0.1:9879 > "$out/app.log" 2>&1 &
  app=$!
  sleep 5
  "$root/target/debug/examples/eis_inject" 640 400 > "$out/inject.log" 2>&1 || true
  sleep 1
  kill $app; sleep 1; kill $host $kwin 2>/dev/null || true
  wait
' > "$out/session.log" 2>&1

# Services the test's session buses started (xdg-desktop-portal, ksecretd)
# outlive them: end whatever still runs with this test's settings.
for p in $(pgrep -u "$(id -u)" .); do
  if [ "$p" != "$$" ] &&
    tr '\0' '\n' 2>/dev/null < /proc/"$p"/environ | grep -q "^XDG_CONFIG_HOME=$out/"; then
    kill "$p" 2>/dev/null || true
  fi
done
sleep 1

# The wire events, in order, without timestamps or pointer positions.
grep -o "input .*" "$out/host.log" | sed -E "s/MoveAbs \{.*\}/MoveAbs/; s/MoveRel \{.*\}/MoveRel/" \
  | uniq > "$out/events.txt"
cat > "$out/expected.txt" <<'EXPECTED'
input ReleaseAll
input MoveAbs
input Button { button: Left, down: true }
input Button { button: Left, down: false }
input Key { usage: 4, down: true }
input Key { usage: 4, down: false }
input Key { usage: 225, down: true }
input Key { usage: 5, down: true }
input Key { usage: 5, down: false }
input Key { usage: 225, down: false }
input Key { usage: 40, down: true }
input Key { usage: 40, down: false }
input Scroll { dx: 0.0, dy: 120.0, precise: false }
input Scroll { dx: 0.0, dy: 15.0, precise: true }
input Key { usage: 224, down: true }
input Key { usage: 226, down: true }
input Key { usage: 225, down: true }
input Key { usage: 225, down: false }
input Key { usage: 226, down: false }
input Key { usage: 224, down: false }
input Key { usage: 224, down: true }
input Key { usage: 226, down: true }
input Key { usage: 225, down: true }
input Key { usage: 225, down: false }
input Key { usage: 226, down: false }
input Key { usage: 224, down: false }
input MoveRel
input Key { usage: 224, down: true }
input Key { usage: 226, down: true }
input Key { usage: 225, down: true }
input Key { usage: 225, down: false }
input Key { usage: 226, down: false }
input Key { usage: 224, down: false }
EXPECTED
# ReleaseAll (focus changes, closing) depends on timing: not compared.
grep -v '^input ReleaseAll$' "$out/expected.txt" > "$out/expected.cmp"
grep -v '^input ReleaseAll$' "$out/events.txt" > "$out/events.cmp"
if diff -u "$out/expected.cmp" "$out/events.cmp"; then
  echo "PASS: every injected event reached the host as expected"
  rm -r -- "$out"
else
  echo "FAIL: see the diff above and the logs in $out"
  exit 1
fi

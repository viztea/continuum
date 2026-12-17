#!/bin/sh
# End-to-end clipboard test for the Linux app, without touching your
# desktop: two nested, virtual KWins, one for a test-pattern host using its
# session's clipboard (CONTINUUM_TESTPATTERN_CLIPBOARD) and one for the app
# streaming it. Text copied on either side (examples/wl_copy.rs) must be
# pasteable on the other (examples/wl_paste.rs).
#
#   cargo build --release -p continuum-desktop-linux -p continuum-host
#   cargo build --release -p continuum-host --examples
#   continuum-desktop-linux/tests/clipboard_e2e.sh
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
  bin=$root/target/release
  # The host side gets its own bus too: two KWins would both want its name.
  dbus-run-session -- sh -c "
    kwin_wayland --virtual --socket continuum-e2e-ca --width 1280 --height 800 \
      --no-lockscreen --no-global-shortcuts --no-kactivities > $out/kwin-a.log 2>&1 &
    echo \$! > $out/kwin-a.pid
    wait
  " &
  kwin_wayland --virtual --socket continuum-e2e-cb --width 1280 --height 800 \
    --no-lockscreen --no-global-shortcuts --no-kactivities > "$out/kwin-b.log" 2>&1 &
  kwin_b=$!
  for i in $(seq 50); do
    [ -S "$XDG_RUNTIME_DIR/continuum-e2e-ca" ] && [ -S "$XDG_RUNTIME_DIR/continuum-e2e-cb" ] && break
    sleep 0.1
  done
  WAYLAND_DISPLAY=continuum-e2e-ca CONTINUUM_TESTPATTERN_CLIPBOARD=1 "$bin/continuum-host" \
    --source testpattern --trust-any --no-mdns --no-audio --bind 127.0.0.1:9875 \
    > "$out/host.log" 2>&1 &
  host=$!
  sleep 1
  WAYLAND_DISPLAY=continuum-e2e-cb XDG_CONFIG_HOME="$out/cfg" "$bin/continuum" 127.0.0.1:9875 \
    > "$out/app.log" 2>&1 &
  app=$!
  sleep 5
  WAYLAND_DISPLAY=continuum-e2e-ca "$bin/examples/wl_copy" "from the host" 8 > "$out/copy-a.log" 2>&1 &
  sleep 3
  WAYLAND_DISPLAY=continuum-e2e-cb "$bin/examples/wl_paste" > "$out/viewer.txt" 2> "$out/paste-b.log" || true
  WAYLAND_DISPLAY=continuum-e2e-cb "$bin/examples/wl_copy" "from the viewer" 8 > "$out/copy-b.log" 2>&1 &
  sleep 3
  WAYLAND_DISPLAY=continuum-e2e-ca "$bin/examples/wl_paste" > "$out/host.txt" 2> "$out/paste-a.log" || true
  kill $app; sleep 1
  kill $host $kwin_b "$(cat "$out/kwin-a.pid")" 2>/dev/null || true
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

fail=0
check() {
  if [ "$(cat "$out/$2")" = "$3" ]; then echo "ok:   $1"; else echo "FAIL: $1 (got \"$(cat "$out/$2")\")"; fail=1; fi
}
check "copied on the host, pasted on the viewer" viewer.txt "from the host"
check "copied on the viewer, pasted on the host" host.txt "from the viewer"
if [ $fail = 0 ]; then
  echo "PASS"
  rm -r -- "$out"
else
  echo "logs in $out"
  exit 1
fi

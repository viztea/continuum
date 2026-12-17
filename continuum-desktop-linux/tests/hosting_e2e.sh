#!/bin/sh
# End-to-end hosting test for the Linux app, without touching your desktop
# or your host: a nested, virtual KWin on its own session bus, with
# stand-in notification and tray servers (fake_notifyd.py, which clicks
# "Accept new viewers"; fake_sniwatcher.py), runs the app hosting the test
# pattern. A headless viewer (the probe example) connects unpaired and is
# turned away; the notification's button pairs its second try. Checks the
# notifications, the pairing, Accept new viewers turning itself off, the
# tray menu, and that the tray item registers once (quitting included).
# A stub systemctl keeps a continuum-host user service you run out of it.
#
#   cargo build --release -p continuum-desktop-linux -p continuum-host
#   cargo build --release -p continuum-viewer-ffi --example probe
#   continuum-desktop-linux/tests/hosting_e2e.sh
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
tests=$root/continuum-desktop-linux/tests
python3 -c 'import gi' 2>/dev/null || { echo "SKIP: needs PyGObject (python-gobject)"; exit 0; }
out=$(mktemp -d)
# Everything, the nested KWins included (they save their settings, output
# layout and shortcuts on exit), keeps its files in $out, not in yours.
export XDG_CONFIG_HOME="$out/home/config" XDG_DATA_HOME="$out/home/data" \
  XDG_STATE_HOME="$out/home/state" XDG_CACHE_HOME="$out/home/cache"
mkdir -p "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME"
mkdir -p "$out/bin" "$out/cfg/continuum" "$out/probe-tmp"
cat > "$out/bin/systemctl" <<'STUB'
#!/bin/sh
exit 3
STUB
cat > "$out/bin/host" <<HOST
#!/bin/sh
# The test pattern on 127.0.0.1:9876, whatever --bind the app asks for.
for a in "\$@"; do
  shift
  if [ "\$a" = --bind ]; then skip=1; continue; fi
  if [ "\${skip:-0}" = 1 ]; then skip=0; continue; fi
  set -- "\$@" "\$a"
done
exec "$root/target/release/continuum-host" --source testpattern --bind 127.0.0.1:9876 "\$@"
HOST
chmod +x "$out/bin/systemctl" "$out/bin/host"
echo '{"host":{"enabled":true,"advertise":false,"audio":false,"clipboard":false,
  "virtual_display":false,"accept_new":false,"notify":true}}' > "$out/cfg/continuum/linux-app.json"
export out root tests

dbus-run-session -- sh -c '
  python3 "$tests/fake_notifyd.py" "$out/notifications.log" &
  notifyd=$!
  python3 "$tests/fake_sniwatcher.py" "$out/watcher.log" &
  watcher=$!
  kwin_wayland --virtual --socket continuum-e2e-host --width 1280 --height 800 \
    --no-lockscreen --no-global-shortcuts --no-kactivities > "$out/kwin.log" 2>&1 &
  kwin=$!
  for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/continuum-e2e-host" ] && break; sleep 0.1; done
  WAYLAND_DISPLAY=continuum-e2e-host XDG_CONFIG_HOME="$out/cfg" PATH="$out/bin:$PATH" \
    CONTINUUM_HOST_BIN="$out/bin/host" "$root/target/release/continuum" --background \
    > "$out/app.log" 2>&1 &
  app=$!
  sleep 4
  probe() {
    # Its key and pinned hosts live in $TMPDIR/continuum-probe: a new viewer.
    TMPDIR="$out/probe-tmp" timeout 10 "$root/target/release/examples/probe" \
      127.0.0.1:9876 2 > "$out/probe$1.log" 2>&1 || true
  }
  probe 1
  sleep 5
  probe 2
  sleep 3
  item=$(awk "/REGISTER/ {print \$3}" "$out/watcher.log" | tail -1)
  gdbus call --session --dest "$item" --object-path /MenuBar \
    --method com.canonical.dbusmenu.GetLayout -- 0 -1 "@as []" > "$out/menu.txt" 2>&1 || true
  kill $app; sleep 3
  kill $kwin $notifyd $watcher 2>/dev/null || true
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
  if eval "$2"; then echo "ok:   $1"; else echo "FAIL: $1"; fail=1; fi
}
check "the unpaired viewer was turned away, with a notification" \
  "grep -q \"summary='A viewer was turned away'.*actions=\['accept'\" '$out/notifications.log'"
check "its Accept new viewers button was clicked" "grep -q '^CLICK' '$out/notifications.log'"
check "its second try was paired and streamed" "grep -q '^display 0' '$out/probe2.log'"
check "a notification said someone is viewing this PC" \
  "grep -q \"summary='Someone is viewing this PC'\" '$out/notifications.log'"
check "Accept new viewers turned itself off after" \
  "grep -q '\"accept_new\": false' '$out/cfg/continuum/linux-app.json'"
check "the tray menu has the hosting items" \
  "grep -q \"'label': <'Stop Hosting'>\" '$out/menu.txt' && grep -q \"'label': <'Accept New Viewers'>\" '$out/menu.txt'"
check "the tray item registered once (quitting included)" \
  "[ \$(grep -c REGISTER '$out/watcher.log') = 1 ]"
if [ $fail = 0 ]; then
  echo "PASS"
  rm -r -- "$out"
else
  echo "logs in $out"
  exit 1
fi

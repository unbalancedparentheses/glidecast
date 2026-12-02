#!/usr/bin/env bash
# The desktop's notifications over glidecast, in a throwaway session on the desktop: its own
# session bus (dbus-run-session; never the live session's), a niri nested in a headless sway,
# mako as the notification daemon (owning org.freedesktop.Notifications, as swaync does in
# the real session), its own tmux server, glidecast-server on loopback port 7424 and
# glidecast-probe as the client. notify-send posts; checks:
#   1. a notification reaches the client: app, summary, body without its markup, urgency;
#   2. the daemon still shows it (glidecast only watches);
#   3. one from glidecast itself isn't forwarded;
#   4. a burst is coalesced: three at once, then the newest with "(+N more)";
#   5. one posted while no client is connected reaches the next (a reconnect);
#   6. one posted from a terminal names that terminal's niri window, and so does one posted
#      inside tmux in another terminal (through the tmux client attached to its session).
# Everything is built from this working tree and stopped at the end.
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
ssh "$DESKTOP" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/.cache/glidecast-bench-src
dir=~/.cache/glidecast-test-notify; mkdir -p "$dir"; cd "$dir"
rm -f ./*.log go-*
for p in server:"$FLAKE#server" sway:nixpkgs#sway niri:nixpkgs#niri foot:nixpkgs#foot \
  mako:nixpkgs#mako notify:nixpkgs#libnotify tmux:nixpkgs#tmux; do
  nix build -o "${p%%:*}" "${p#*:}" 2>/dev/null
done
printf 'output HEADLESS-1 resolution 1280x720 bg #202830 solid_color\n' > sway.config
# Two terminals, each waiting for its go-file and then posting: one plainly, one in tmux.
wait_then() { echo "while [ ! -e $dir/go-$1 ]; do sleep 0.2; done; $dir/notify/bin/notify-send -a $1 'from $1' 'posted in $1'; exec cat"; }
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
prefer-no-csd
spawn-at-startup "$dir/foot/bin/foot" "-T" "plain" "sh" "-c" "$(wait_then plain)"
spawn-at-startup "$dir/foot/bin/foot" "-T" "tmuxed" "$dir/tmux/bin/tmux" "-f" "/dev/null" "new-session" "sh -c \"$(wait_then tmuxed)\""
C
cat > inside.sh <<'INSIDE'
set -e
dir=$1; cd "$dir"
export TMUX_TMPDIR=$dir/tmux-sockets; mkdir -p "$TMUX_TMPDIR"
export PATH=$dir/tmux/bin:$PATH
stop() {
  pkill -f '[g]lidecast-test-notify/server/bin/glidecast-server' || true
  pkill -f '[g]lidecast-test-notify/mako' || true
  "$dir/tmux/bin/tmux" kill-server 2>/dev/null || true
  pkill -f '[g]lidecast-test-notify/niri.kdl' || true
  pkill -f '[g]lidecast-test-notify/sway.config' || true
}
trap stop EXIT
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
appeared() {
  for _ in $(seq 1 40); do
    d=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
    [ -n "$d" ] && { echo "$d"; return; }
    sleep 0.5
  done
  echo "no new Wayland display" >&2; exit 1
}
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-notify-sway.sock \
  nohup timeout 150 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 145 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
export WAYLAND_DISPLAY=$nd
sleep 2
export NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$WAYLAND_DISPLAY".*.sock | head -1)
nohup timeout 140 "$dir/mako/bin/mako" > mako.log 2>&1 < /dev/null &
sleep 1
send() { timeout 5 "$dir/notify/bin/notify-send" "$@"; }
probe=$dir/server/bin/glidecast-probe
"$dir/server/bin/glidecast-server" allow "$("$probe" --fingerprint-self)" test >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
GLIDECAST_VERBOSE=1 nohup timeout 130 "$dir/server/bin/glidecast-server" --listen 127.0.0.1:7424 --view-only \
  > server.log 2>&1 < /dev/null &
sleep 1
GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_NOTIFY=1 timeout 50 "$probe" 127.0.0.1:7424 36 > a.log 2>&1 &
pa=$!
sleep 3
send -a builder -u critical "build done" "<b>all</b> green &amp; fast"
send -a glidecast "from glidecast itself" "skip me"
sleep 10  # the burst budget (three in nine seconds) whole again
for i in 1 2 3 4 5 6; do send -a burst "burst $i" "n $i"; done
sleep 1
shown=$("$dir/mako/bin/makoctl" list 2>/dev/null | grep -c 'build done' || true)
sleep 9  # the burst's last, then the terminals'
touch go-plain; sleep 1; touch go-tmuxed
"$dir/niri/bin/niri" msg -j windows > windows.json
wait $pa || true
sleep 1
send -a later "while away" "for the reconnect"
GLIDECAST_FINGERPRINT=$fp GLIDECAST_PROBE_NOTIFY=1 timeout 20 "$probe" 127.0.0.1:7424 3 > b.log 2>&1 || true
win() { grep -oE "\"id\":[0-9]+,\"title\":\"$1\"" windows.json | grep -oE '[0-9]+' | head -1; }
plain=$(win plain); tmuxed=$(win tmuxed)
ok=1
check() { if eval "$2"; then echo "ok: $1"; else echo "FAIL: $1"; ok=0; fi; }
check "a notification reached the client" \
  "grep -q 'probe notification: \"builder\" \"build done\" \"all green & fast\" urgency 2' a.log"
check "the daemon showed it too" "[ \"$shown\" -ge 1 ]"
check "glidecast's own wasn't forwarded" "! grep -q 'from glidecast itself' a.log"
check "the burst: three at once" "[ \$(grep -c '\"burst [123]\"' a.log) = 3 ]"
check "the burst: the newest stands for the rest" "grep -qF '\"burst 6\" \"n 6\\n(+2 more)\"' a.log"
check "the burst: nothing else of it" "! grep -q '\"burst [45]\"' a.log"
check "one made while away reached the reconnect" "grep -q 'while away' b.log"
check "a terminal's names its window ($plain)" "[ -n '$plain' ] && grep -q '\"from plain\".* window $plain ' a.log"
check "one in tmux names its terminal's window ($tmuxed)" "[ -n '$tmuxed' ] && grep -q '\"from tmuxed\".* window $tmuxed ' a.log"
grep -h '^probe notification' a.log b.log || true
grep -i notif server.log || true
[ $ok = 1 ]
INSIDE
exec "$(command -v dbus-run-session)" -- bash inside.sh "$dir"
REMOTE

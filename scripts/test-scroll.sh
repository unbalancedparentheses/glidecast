#!/usr/bin/env bash
# Scrolling a terminal through the real client (this Mac's glidecast as --bench: no focus
# taken), into a throwaway niri nested in a throwaway headless sway on the desktop (nothing
# reaches the live session): foot running tmux (mouse on, the desktop's WheelUpPane binding:
# the wheel enters copy mode and scrolls), niri's Mod+Wheel bindings as on the desktop. Each
# step is a client run of trackpad scrolls through App::scroll, after something else that
# went through the input path (accented characters, a sideways swipe, Super shortcuts); after
# each, tmux says whether its pane scrolled.
#
#   scripts/test-scroll.sh
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
CLIENT=${CLIENT:-target/release/glidecast}
ADDR=${ADDR:-$(ssh "$DESKTOP" tailscale ip -4)}
PORT=7426
ME=$("$CLIENT" --fingerprint-self)
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-src/"
remote() { ssh "$DESKTOP" ADDR="$ADDR" PORT=$PORT ME="$ME" bash -s; }
stop() {
  remote <<'R' || true
pkill -f '[g]lidecast-test-scroll/server/bin/glidecast-server' || true
pkill -f '[g]lidecast-test-scroll/niri.kdl' || true
pkill -f '[g]lidecast-test-scroll/sway.config' || true
tmux -L glidecast-test-scroll kill-server 2>/dev/null || true
R
}
trap stop EXIT
FP=$(remote <<'R'
set -e
dir=~/.cache/glidecast-test-scroll; mkdir -p "$dir"; cd "$dir"
FLAKE=path:$HOME/.cache/glidecast-bench-src
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway niri foot tmux; do nix build -o $p nixpkgs#$p 2>/dev/null; done
cat > sway.config <<C
output HEADLESS-1 resolution 1920x1080 bg #202830 solid_color
default_border none
C
cat > tmux.conf <<'C'
set -g mouse on
bind -T copy-mode-vi WheelUpPane send -X -N 3 scroll-up
bind -n WheelUpPane if-shell -F -t = "#{mouse_any_flag}" "send-keys -M" "if -Ft= '#{pane_in_mode}' 'send-keys -M' 'copy-mode -e'"
C
cat > term.sh <<C
exec $dir/tmux/bin/tmux -L glidecast-test-scroll -f $dir/tmux.conf new-session "seq -f 'line %04g' 1 500; exec cat"
C
cat > niri.kdl <<C
hotkey-overlay { skip-at-startup; }
animations { slowdown 0.8; }
prefer-no-csd
layout { gaps 12; default-column-width { proportion 0.5; }; }
spawn-at-startup "$dir/foot/bin/foot" "sh" "$dir/term.sh"
spawn-at-startup "$dir/foot/bin/foot" "sh" "$dir/term.sh"
binds {
    Mod+WheelScrollDown { focus-column-right; }
    Mod+WheelScrollUp { focus-column-left; }
    Mod+WheelScrollRight { focus-column-right; }
    Mod+WheelScrollLeft { focus-column-left; }
    Mod+Shift+WheelScrollDown cooldown-ms=150 { focus-workspace-down; }
    Mod+Shift+WheelScrollUp cooldown-ms=150 { focus-workspace-up; }
    Mod+T { spawn "true"; }
}
C
gpu=$(ls /dev/dri/renderD* | head -1)
appeared() {
  for _ in $(seq 1 40); do
    d=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
    [ -n "$d" ] && { echo "$d"; return; }
    sleep 0.5
  done
  echo "no new Wayland display" >&2; exit 1
}
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
  SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-test-scroll-sway.sock \
  nohup timeout 600 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
sw=$(appeared)
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
rm -f niri.log
WAYLAND_DISPLAY=$sw NIRI_SOCKET= nohup timeout 590 "$dir/niri/bin/niri" -c "$dir/niri.kdl" \
  > niri.log 2>&1 < /dev/null &
# niri says which display it made (a stale socket of an earlier one may share the name).
for _ in $(seq 1 40); do
  nd=$(grep -oE 'listening on Wayland socket: wayland-[0-9]+' niri.log | grep -oE 'wayland-[0-9]+$' || true)
  [ -n "$nd" ] && break
  sleep 0.5
done
echo "$nd" > display
sleep 3
export WAYLAND_DISPLAY=$nd NIRI_SOCKET=$(ls "$XDG_RUNTIME_DIR"/niri."$nd".*.sock | head -1)
"$dir/server/bin/glidecast-server" allow "$ME" test >/dev/null
GLIDECAST_VERBOSE=1 nohup timeout 580 "$dir/server/bin/glidecast-server" --listen "$ADDR:$PORT" \
  > server.log 2>&1 < /dev/null &
sleep 2
"$dir/server/bin/glidecast-server" fingerprint
R
)
# Where the focused pane is: in copy mode or not, and how far back.
pane() {
  remote <<'R'
t() { ~/.cache/glidecast-test-scroll/tmux/bin/tmux -L glidecast-test-scroll "$@"; }
for s in $(t list-sessions -F '#{session_name}'); do
  t display -p -t "$s" '#{pane_in_mode}:#{scroll_position}' | tr '\n' ' '
done
for s in $(t list-sessions -F '#{session_name}'); do t send-keys -t "$s" -X cancel 2>/dev/null || true; done
R
}
run() { # label, keys
  local out
  out=$(GLIDECAST_BENCH_KEYS=$2 GLIDECAST_BENCH_GAP_MS=300 \
    "$CLIENT" --video "$ADDR:$PORT" --fingerprint "$FP" --bench "$3" 2>&1 |
    grep -E '^bench video: key' | sed -E 's/.*\(([0-9]+) missed\).*/\1 missed/' || true)
  echo "$1: $out; tmux panes (in copy mode:lines back): $(pane)"
}
U=f0000001
run "wheel up x6" $U 6
run "accents, then wheel up x6" e1,e9,f1,$U,$U,$U,$U,$U,$U 9
run "sideways swipe, then wheel up x6" f0000003,$U,$U,$U,$U,$U,$U 7
run "Super+t, then wheel up x6" ffeb,74,$U,$U,$U,$U,$U,$U 8
run "wheel up x6 again" $U 6
echo "server's input log (wheel, buttons, modifiers):"
remote <<'R'
grep -E 'input: (Scroll|Button|Key)' ~/.cache/glidecast-test-scroll/server.log | tail -12
R

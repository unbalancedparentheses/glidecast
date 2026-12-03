#!/usr/bin/env bash
# Loss repair (feature::REPAIR) under a bad network, on the desktop with no window anywhere
# and nothing of the live session touched: a throwaway headless sway (foot), and
# glidecast-server and glidecast-probe on loopback inside a network namespace of their own
# (`unshare -rn`, no root) whose loopback has netem's delay and loss, both ways (each packet
# crosses it once: RTT = 2 x delay). docs/benchmark.md, "Loss repair".
#
# Workloads: `type` (keys one at a time, each timed to the frame that answers it, the frame
# taken out of the reassembler as the client would), `scroll` (a terminal printing 50 lines a
# second; how long the picture waits between frames) and `flood` (27 lines of random
# base64 20 times a second: most of the screen changes every frame, several Mbit/s), `spin`
# (a clock of nanoseconds redrawn every 5 ms: a little moving all the time, no input) and
# `typespin` (typing, as `type`, with that clock in a corner).
# Each row: the repair mode on the server (off: the probe doesn't offer it; nack: resends
# only; fec: parity always; auto: parity when the round trip is long and there is loss), or
# for a weak link (RATE), degrading in order (degrade, the default) or not (nodegrade), or
# background motion at the full frame rate (quiet0) or not (default).
#
#   scripts/bench-loss.sh
#   RTTS="30 100" LOSSES="1 5" MODES="off nack fec auto" WORK="type scroll" scripts/bench-loss.sh
#   KEYS=200 SECS=20 FEC_RTT=20 scripts/bench-loss.sh
#   RATE=3mbit LOSSES=0 MODES="nodegrade degrade" WORK=scroll scripts/bench-loss.sh
#                                  netem's rate too: a weak link (the ladder's log is shown)
#   SERVER_ENV="GLIDECAST_QUIET_FPS=0" ...  more of the server's environment
#                                  (GLIDECAST_FRAME_LOG=1: a line per frame and the pacer's
#                                  second, in server-*.log there)
#   SERVER_ARGS="--bitrate 2000" PROBE_ENV=... ...  the server's arguments, the probe's env
#   VIEW=0,0,960,540,960,540 OVERVIEW=1 ...   the probe asks for that viewport and takes the
#                                  overview (what degrades first)
#
# Environment: DESKTOP (ssh name, default desktop), SIZE (sway's output, 1920x1080).
set -euo pipefail
DESKTOP=${DESKTOP:-desktop}
rsync -a --delete --exclude target --exclude result --exclude .git \
  "$(git rev-parse --show-toplevel)/" "$DESKTOP:.cache/glidecast-bench-loss-src/"
ssh "$DESKTOP" RTTS="'${RTTS:-30 100}'" LOSSES="'${LOSSES:-1 5}'" MODES="'${MODES:-off nack fec auto}'" \
  WORK="'${WORK:-type scroll}'" KEYS="${KEYS:-200}" SECS="${SECS:-20}" FEC_RTT="${FEC_RTT:-20}" \
  SIZE="${SIZE:-1920x1080}" RATE="'${RATE:-}'" SERVER_ENV="'${SERVER_ENV:-}'" PROBE_ENV="'${PROBE_ENV:-}'" SERVER_ARGS="'${SERVER_ARGS:-}'" VIEW="${VIEW:-}" OVERVIEW="${OVERVIEW:-}" bash -s <<'REMOTE'
set -e
FLAKE=path:$HOME/.cache/glidecast-bench-loss-src
dir=~/.cache/glidecast-bench-loss; mkdir -p "$dir"; cd "$dir"
stop() {
  pkill -f '[g]lidecast-bench-loss/sway.config' || true
  pkill -f '[g]lidecast-bench-loss/server/bin/glidecast-server' || true
}
trap stop EXIT
export XDG_RUNTIME_DIR=/run/user/$(id -u) XDG_CONFIG_HOME=$dir
gpu=$(ls /dev/dri/renderD* | head -1)
nix build -o server "$FLAKE#server" 2>/dev/null
for p in sway foot iproute2; do nix build -o $p nixpkgs#$p 2>/dev/null; done
"$dir/server/bin/glidecast-server" allow "$("$dir/server/bin/glidecast-probe" --fingerprint-self)" bench >/dev/null
fp=$("$dir/server/bin/glidecast-server" fingerprint)
# A clock of nanoseconds, redrawn every 5 ms in place (or in the top right corner, the cursor
# kept where it was).
cat > spin.sh <<'S'
while :; do
  if [ "$1" = corner ]; then printf '\e7\e[1;100H%s\e8' "$(date +%N)"; else printf '\r%s' "$(date +%N)"; fi
  sleep 0.005
done
S
for work in $WORK; do
  case $work in
    type) cmd=cat ;;
    spin) cmd="bash $dir/spin.sh" ;;
    typespin) cmd="bash $dir/spin.sh corner & cat" ;;
    flood) cmd='while :; do head -c 3000 /dev/urandom | base64 -w 150; sleep 0.05; done' ;;
    *) cmd='i=0; while :; do i=$((i+1)); echo "$i the quick brown fox jumps over the lazy dog $(date +%N)"; sleep 0.02; done' ;;
  esac
  cat > sway.config <<C
output HEADLESS-1 resolution $SIZE@60Hz bg #202830 solid_color
default_border none
exec foot -o font=monospace:size=14 sh -c '$cmd'
C
  before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' || true)
  WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDER_DRM_DEVICE=$gpu WAYLAND_DISPLAY= \
    PATH=$dir/foot/bin:$PATH SWAYSOCK=$XDG_RUNTIME_DIR/glidecast-bench-loss-sway.sock \
    nohup timeout 3000 "$dir/sway/bin/sway" -c "$dir/sway.config" > sway.log 2>&1 < /dev/null &
  sleep 3
  export WAYLAND_DISPLAY=$(comm -13 <(echo "$before") <(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$') | head -1)
  for rtt in $RTTS; do for loss in $LOSSES; do for mode in $MODES; do
    probe_repair=1; smode=$mode; degrade=1; quiet=
    case $mode in
      off) probe_repair=0; smode=auto ;;
      nodegrade) smode=auto; degrade=0 ;;
      degrade|default) smode=auto ;;
      quiet0) smode=auto; quiet=GLIDECAST_QUIET_FPS=0 ;;
    esac
    rate=; [ -n "$RATE" ] && rate="rate $RATE"
    view=; [ -n "$VIEW" ] && view="GLIDECAST_PROBE_VIEW=$VIEW"
    [ -n "$OVERVIEW" ] && view="$view GLIDECAST_PROBE_OVERVIEW=1"
    if [ "$work" = type ] || [ "$work" = typespin ]; then pe="GLIDECAST_PROBE_KEYS=$KEYS GLIDECAST_PROBE_GAP_MS=100"; secs=300; else pe=; secs=$SECS; fi
    out=$(unshare -rn bash -c "
      export PATH=$dir/iproute2/bin:\$PATH
      ip link set lo up
      tc qdisc add dev lo root netem delay $((rtt / 2))ms loss $loss% $rate
      env GLIDECAST_DEGRADE=$degrade GLIDECAST_REPAIR=$smode GLIDECAST_FEC_RTT_MS=$FEC_RTT $SERVER_ENV $quiet timeout 400 $dir/server/bin/glidecast-server --listen 127.0.0.1:7423 $SERVER_ARGS > server-$work-$rtt-$loss-$mode.log 2>&1 &
      sleep 2
      env $pe $view $PROBE_ENV GLIDECAST_REPAIR=$probe_repair GLIDECAST_FINGERPRINT=$fp timeout 360 \
        $dir/server/bin/glidecast-probe 127.0.0.1:7423 $secs 2> probe-$work-$rtt-$loss-$mode.log
      kill %1; wait
    " | grep -E '^frames|^overview|^repair|^probe keys' || true)
    echo "== $work rtt $rtt ms, loss $loss%, $mode"
    echo "$out" | sed 's/^/   /'
    echo "   server: $(grep -h 'repair: Repair\|repair: parity\|repair: resends\|weak link' server-$work-$rtt-$loss-$mode.log | sed 's/glidecast-server: //' | tr '\n' ' ' | cut -c1-600)"
  done; done; done
  pkill -f '[g]lidecast-bench-loss/sway.config' || true
  sleep 1
done
REMOTE

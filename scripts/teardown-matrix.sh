#!/usr/bin/env bash
# Every way of leaving the demo must restore the terminal.
# Cases:
#   (a) click Quit  (b) Ctrl+Q  (c) Ctrl+C with nothing focused  (d) panic  (e) SIGTERM
#   (f) two terminating signals back to back (TERM then HUP)            × $REPS
#   (g) panic while a multi-piece frame is being written (direct transport,
#       2560×1600 window, panic on frame 2)                              × $REPS
# After the app exits, etui-probe reports the terminal state into after.txt.
#   scripts/teardown-matrix.sh [a b c d e f g]      (REPS=3 by default for f and g)
set -euo pipefail
cd "$(dirname "$0")/.."
S=scripts/kitty-xvfb.sh
FAILS=0
check() {
  local d=$1
  shift
  if "$@"; then echo "PASS  $d"; else
    echo "FAIL  $d"
    FAILS=$((FAILS + 1))
  fi
}
# Pixels of the egui panel colour (#1B1B1B), which covers most of any UI tile.
panel_px() {
  magick "$1" +transparent '#1B1B1B' -alpha extract -format '%[fx:mean*w*h]' info: |
    awk '{ printf "%d\n", $1 }'
}

cargo build --release -p etui-kitty --examples -p etui-core --example etui-probe 2>&1 | tail -1
target/release/examples/render_png --rects target/kx-td/rects.tsv 2>/dev/null

for c in "${@:-a b c d e f g}"; do
  for case in $c; do
    reps=1
    [[ $case == f || $case == g ]] && reps=${REPS:-3}
    for rep in $(seq "$reps"); do
      tag=$case
      ((reps > 1)) && tag=$case-$rep
      export KX_OUT=target/kx-td-$tag
      rm -rf "$KX_OUT"
      mkdir -p "$KX_OUT"
      out=$(cd "$KX_OUT" && pwd)
      bin=demo
      envs=""
      unset KX_SCREEN KX_WIN KX_SHOT
      case $case in
        d) bin=panic_test ;;
        g)
          bin=panic_test
          envs="ETUI_TRANSPORT=direct PANIC_FRAME=2"
          export KX_SCREEN=2560x1600 KX_WIN=2560x1600 KX_SHOT=2560x1596+0+0
          ;;
      esac
      "$S" start -- sh -c "env ETUI_LOG='$out/etui.log' ETUI_STATS=1 $envs target/release/examples/$bin; \
        echo exit=\$? | tee '$out/exit.txt'; target/release/examples/etui-probe > '$out/after.txt' 2>&1; sleep 60"
      sleep 1
      "$S" shot before
      pid=$(sed -n 's/^\[start\] pid=\([0-9]*\).*/\1/p' "$out/etui.log" | head -1)
      case $case in
        a)
          read -r x y < <(awk -F'\t' '$2 == "Quit" { printf "%d %d\n", ($3 + $5) / 2, ($4 + $6) / 2; exit }' target/kx-td/rects.tsv)
          "$S" click "$x" "$y"
          ;;
        b) "$S" key ctrl+q ;;
        c) "$S" key ctrl+c ;;
        d | g) ;;
        e) kill -TERM "$pid" ;;
        f)
          kill -TERM "$pid"
          kill -HUP "$pid"
          ;;
      esac
      for _ in $(seq 30); do
        grep -q probe_ms "$out/after.txt" 2>/dev/null && break
        sleep 0.2
      done
      sleep 0.3
      "$S" shot after
      want="exit=0"
      [[ $case == d || $case == g ]] && want="exit=101"
      [[ $case == f ]] && want="exit=(129|143)"
      echo "-- case $tag ($bin, pid $pid): $(cat "$out/exit.txt" 2>/dev/null)"
      check "$tag: $want" grep -qxE "$want" "$out/exit.txt"
      for kv in kbd_flags=0 mode_1002=2 mode_1003=2 mode_1006=2 mode_1016=2 mode_1004=2 mode_2004=2 \
        mode_2048=2 mode_1049=2 mode_25=1 termios_icanon=1 termios_echo=1 termios_isig=1; do
        check "$tag: $kv" grep -qx "$kv" "$out/after.txt"
      done
      check "$tag: no /dev/shm/etui-*" test "$(find /dev/shm -maxdepth 1 -name 'etui-*' | wc -l)" -eq 0
      panel=$(panel_px "$out/after.png")
      before=$(panel_px "$out/before.png")
      check "$tag: no UI pixels left after exit ($panel panel-coloured px; $before while running)" \
        test "$panel" -lt 100
      if [[ $case == d || $case == g ]]; then
        check "$tag: panic message in the log" grep -q 'panic_test: deliberate panic' "$out/etui.log"
      fi
      if [[ $case == g ]]; then
        check "$tag: first frame is multi-piece (> 64 KB)" \
          awk '/^\[stats\].*pass=1 /{ for (i = 1; i <= NF; i++) if ($i ~ /^pty_bytes=/) { split($i, a, "="); exit !(a[2] > 65536) } }' "$out/etui.log"
      fi
      "$S" stop
      sleep 0.3
    done
  done
done
echo
if ((FAILS)); then
  echo "$FAILS check(s) FAILED"
  exit 1
fi
echo "all checks passed"

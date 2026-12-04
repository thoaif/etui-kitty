#!/usr/bin/env bash
# Drive a kitty window under Xvfb for visual verification.
#
#   KX_OUT=target/kx scripts/kitty-xvfb.sh start -- CMD... # Xvfb + kitty running CMD
#   scripts/kitty-xvfb.sh shot NAME                        # $KX_OUT/NAME.png (1280x798)
#   scripts/kitty-xvfb.sh move X Y | click X Y [BTN] | drag X1 Y1 X2 Y2 [STEPS] [DELAY_S]
#   scripts/kitty-xvfb.sh wheel X Y up|down N | key SPEC... | type TEXT | send TEXT
#   scripts/kitty-xvfb.sh resize W H | center LABEL [RECTS] | stop
#   scripts/kitty-xvfb.sh park | dclick X Y | keydown SPEC | keyup SPEC | gettext
#   scripts/kitty-xvfb.sh drag X1 Y1 X2 Y2 STEPS DELAY_S MODS   # MODS such as shift, ctrl+shift
#   scripts/kitty-xvfb.sh sendfile FILE | xdo XDOTOOL-ARGS…  (WIN = the kitty window)
#
# Coordinates are 0-based canvas pixels. kitty sits at 0,0 with no padding.
# The script uses only display $KX_DISPLAY (default :101) and stops processes by saved PID.
# Logs, PID files, the kitty control socket and screenshots go to $KX_OUT (default target/kx).
# Sizes: KX_SCREEN (Xvfb, default 1280x800), KX_WIN (kitty window, default 1280x800),
# KX_SHOT (screenshot crop, default 1280x798+0+0). KX_FONT_SIZE (default 12).
# KX_KITTY_OPTS: extra kitty options, one per line, in kitty.conf form ("name value";
# blank lines and # comments are skipped), passed as `-o name=value`.
# `park` moves the pointer outside the kitty window (needs KX_SCREEN larger than KX_WIN).
set -euo pipefail

OUT=${KX_OUT:-target/kx}
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
DISP=${KX_DISPLAY:-:101}
SCREEN=${KX_SCREEN:-1280x800}
WIN=${KX_WIN:-1280x800}
SHOT=${KX_SHOT:-1280x798+0+0}

# Runs xdotool from PATH, or from nixpkgs when it is not installed. The path is cached in
# $OUT.
xdo() {
  if [[ ! -s $OUT/xdo ]]; then
    command -v xdotool >"$OUT/xdo" ||
      nix shell nixpkgs#xdotool -c sh -c 'command -v xdotool' >"$OUT/xdo"
  fi
  DISPLAY=$DISP "$(cat "$OUT/xdo")" "$@"
}

wid() { xdo search --class kitty 2>/dev/null | head -1 || true; }

kitty_rc() { env -u WAYLAND_DISPLAY kitty @ --to "unix:$OUT/kitty.sock" "$@"; }

cmd=${1:-}
shift || true
case $cmd in
  start)
    [[ ${1:-} == -- ]] && shift
    if [[ -e /tmp/.X${DISP#:}-lock ]]; then
      echo "display $DISP is already in use" >&2
      exit 1
    fi
    Xvfb "$DISP" -screen 0 "${SCREEN}x24" -nolisten tcp >"$OUT/xvfb.log" 2>&1 &
    echo $! >"$OUT/xvfb.pid"
    sleep 1
    rm -f "$OUT/kitty.sock"
    extra=()
    while IFS= read -r line; do
      line=${line#"${line%%[![:space:]]*}"}
      [[ -z $line || $line == \#* ]] && continue
      extra+=(-o "${line/ /=}")
    done <<<"${KX_KITTY_OPTS:-}"
    env -u WAYLAND_DISPLAY DISPLAY="$DISP" kitty --config NONE \
      -o font_size="${KX_FONT_SIZE:-12}" \
      -o initial_window_width="${WIN%x*}" -o initial_window_height="${WIN#*x}" \
      -o remember_window_size=no -o placement_strategy=top-left -o allow_remote_control=yes \
      ${extra[@]+"${extra[@]}"} \
      --listen-on "unix:$OUT/kitty.sock" "$@" >"$OUT/kitty.log" 2>&1 &
    echo $! >"$OUT/kitty.pid"
    for _ in $(seq 50); do
      [[ -n $(wid) ]] && break
      sleep 0.2
    done
    sleep 1
    ;;
  shot)
    DISPLAY=$DISP import -window root -crop "$SHOT" +repage "$OUT/$1.png"
    ;;
  move)
    xdo mousemove --window "$(wid)" "$1" "$2"
    ;;
  click)
    xdo mousemove --window "$(wid)" "$1" "$2" click "${3:-1}"
    sleep 0.3
    ;;
  drag)
    # drag X1 Y1 X2 Y2 [STEPS=5] [DELAY_S=0.05] [MODS] [BUTTON=1]: one chained xdotool
    # call, so the interpolated moves are evenly spaced. MODS (such as shift, ctrl) are held
    # from before the press until after the release.
    x1=$1 y1=$2 x2=$3 y2=$4 n=${5:-5} d=${6:-0.05} mods=${7:-} b=${8:-1} w=$(wid)
    args=(mousemove --window "$w" "$x1" "$y1" sleep 0.1)
    [[ -n $mods ]] && args+=(keydown "$mods" sleep 0.1)
    args+=(mousedown "$b")
    for ((i = 1; i <= n; i++)); do
      args+=(sleep "$d" mousemove --window "$w" $((x1 + (x2 - x1) * i / n)) $((y1 + (y2 - y1) * i / n)))
    done
    args+=(sleep "$d" mouseup "$b")
    [[ -n $mods ]] && args+=(sleep 0.1 keyup "$mods")
    xdo "${args[@]}"
    sleep 0.3
    ;;
  dclick)
    xdo mousemove --window "$(wid)" "$1" "$2" click --repeat 2 --delay 80 1
    sleep 0.3
    ;;
  park)
    s=${KX_SCREEN:-1280x800}
    xdo mousemove --screen 0 $((${s%x*} - 1)) $((${s#*x} - 1))
    sleep 0.3
    ;;
  keydown)
    xdo keydown "$1"
    sleep 0.15
    ;;
  keyup)
    xdo keyup "$1"
    sleep 0.15
    ;;
  gettext)
    kitty_rc get-text
    ;;
  sendfile)
    # Sends the file's bytes as they are, for example a bracketed paste built with printf.
    kitty_rc send-text --from-file "$1"
    sleep 0.2
    ;;
  xdo)
    # Raw xdotool arguments; the word WIN becomes the kitty window id.
    w=$(wid)
    args=()
    for a in "$@"; do [[ $a == WIN ]] && args+=("$w") || args+=("$a"); done
    xdo "${args[@]}"
    sleep 0.2
    ;;
  wheel)
    btn=5
    [[ $3 == up ]] && btn=4
    xdo mousemove --window "$(wid)" "$1" "$2" click --repeat "$4" --delay 80 "$btn"
    sleep 0.3
    ;;
  key)
    xdo key --delay 60 "$@"
    sleep 0.2
    ;;
  type)
    xdo type --delay 60 "$1"
    sleep 0.2
    ;;
  send)
    kitty_rc send-text "$1"
    sleep 0.2
    ;;
  resize)
    kitty_rc resize-os-window --width "$1" --height "$2" --unit pixels
    sleep 0.5
    ;;
  center)
    awk -F'\t' -v l="$1" '$2 == l { printf "%d %d\n", ($3 + $5) / 2, ($4 + $6) / 2; found = 1; exit }
      END { if (!found) exit 1 }' "${2:-$OUT/rects.tsv}"
    ;;
  stop)
    for f in kitty xvfb; do
      if [[ -s $OUT/$f.pid ]]; then
        pid=$(cat "$OUT/$f.pid")
        kill "$pid" 2>/dev/null || true
        for _ in $(seq 25); do
          kill -0 "$pid" 2>/dev/null || break
          sleep 0.2
        done
        kill -9 "$pid" 2>/dev/null || true
        rm -f "$OUT/$f.pid"
      fi
    done
    ;;
  *)
    sed -n '2,/^set -e/p' "$0"
    exit 2
    ;;
esac

#!/usr/bin/env bash
# Scripted end-to-end run of the demo in kitty under Xvfb.
# A screenshot, an assertion on the etui log, or both follow every action.
#
#   scripts/scenario-demo.sh                       # shm transport, KX_OUT=target/kx
#   ETUI_TRANSPORT=direct KX_OUT=target/kx-direct scripts/scenario-demo.sh
#
# $KX_OUT is deleted and created again at the start of every run.
# Prints PASS or FAIL for each check and the stats for each interaction, and exits
# non-zero on any failure.
set -euo pipefail
cd "$(dirname "$0")/.."

export KX_OUT=${KX_OUT:-target/kx}
rm -rf "$KX_OUT"
mkdir -p "$KX_OUT"
OUT=$(cd "$KX_OUT" && pwd)
S=scripts/kitty-xvfb.sh
LOG=$OUT/etui.log
RP=target/release/examples/render_png
FAILS=0

pass() { echo "PASS  $*"; }
fail() {
  echo "FAIL  $*"
  FAILS=$((FAILS + 1))
}
# check DESCRIPTION CMD... : PASS if CMD succeeds.
check() {
  local d=$1
  shift
  if "$@"; then pass "$d"; else fail "$d"; fi
}
# expect_log REGEX [MIN_COUNT] : wait up to 3 s for MIN_COUNT matching lines (grep -E).
expect_log() {
  local pat=$1 min=${2:-1} n=0
  for _ in $(seq 30); do
    n=$(grep -cE -- "$pat" "$LOG" || true)
    ((n >= min)) && break
    sleep 0.1
  done
  if ((n >= min)); then pass "log has ${min}x: $pat"; else fail "log has ${min}x (got $n): $pat"; fi
}
# ctr RECTS LABEL|role=ROLE : centre "x y" of the topmost matching widget.
ctr() {
  awk -F'\t' -v l="$2" '
    (l ~ /^role=/ ? $1 == substr(l, 6) : $2 == l) {
      printf "%d %d\n", ($3 + $5) / 2, ($4 + $6) / 2; found = 1; exit
    }
    END { if (!found) exit 1 }' "$OUT/$1"
}
mark() { echo "$1 $(wc -l <"$LOG")" >>"$OUT/marks.txt"; }
settle() { sleep "${1:-0.8}"; }

cleanup() { "$S" stop >/dev/null 2>&1 || true; }
trap cleanup EXIT

# 1. Build, headless reference rects for each UI state, start the demo.
cargo build --release -p etui-kitty --examples -p etui-core --example etui-probe 2>&1 | tail -1
$RP --rects "$OUT/rects.tsv" --out "$OUT/ref.png" 2>>"$OUT/render_png.log"
$RP --click Advanced --rects "$OUT/rects_adv.tsv" 2>>"$OUT/render_png.log"
$RP --click Advanced --click role=ComboBox --rects "$OUT/rects_theme.tsv" 2>>"$OUT/render_png.log"
$RP --click Advanced --click role=ComboBox --click Light --click "About…" \
  --rects "$OUT/rects_about.tsv" --out "$OUT/ref_about.png" 2>>"$OUT/render_png.log" || { tail -3 "$OUT/render_png.log"; exit 1; }

"$S" start -- sh -c "env ETUI_LOG='$LOG' ETUI_STATS=1 ETUI_LOG_EVENTS=1 \
  ${ETUI_TRANSPORT:+ETUI_TRANSPORT=$ETUI_TRANSPORT} target/release/examples/demo; \
  echo exit=\$? > '$OUT/exit.txt'; target/release/examples/etui-probe > '$OUT/after.txt' 2>&1; sleep 60"
settle 1
PID=$(sed -n 's/^\[start\] pid=\([0-9]*\).*/\1/p' "$LOG" | head -1)
echo "demo pid=$PID transport=$(grep -o 'transport=[A-Za-z]*' "$LOG" | head -1)"
mark start
"$S" shot 00
check "first frame matches headless render (<1% px differ: $(scripts/imgdiff.sh "$OUT/00.png" "$OUT/ref.png"))" \
  test "$(scripts/imgdiff.sh "$OUT/00.png" "$OUT/ref.png")" -lt 10214

# 2. Counter: + twice, - once, Reset.
mark plus
read -r x y < <(ctr rects.tsv +)
"$S" click "$x" "$y"
"$S" click "$x" "$y"
expect_log 'Clicked\(WidgetInfo \{ role: Button, label: "\+" \}\)' 2
settle
"$S" shot 01
read -r x y < <(ctr rects.tsv -)
"$S" click "$x" "$y"
expect_log 'Clicked\(WidgetInfo \{ role: Button, label: "-" \}\)' 1
settle
"$S" shot 01b
read -r x y < <(ctr rects.tsv Reset)
"$S" click "$x" "$y"
expect_log 'Clicked\(WidgetInfo \{ role: Button, label: "Reset" \}\)' 1
settle
"$S" shot 01c

# 3. Checkbox and radio.
mark checkbox
read -r x y < <(ctr rects.tsv Enabled)
"$S" click "$x" "$y"
expect_log 'role: CheckBox, label: "Enabled", selected: false'
read -r x y < <(ctr rects.tsv Large)
"$S" click "$x" "$y"
expect_log 'role: RadioButton, label: "Large"'
settle
"$S" shot 02

# 4. Slider drag: knob is at 50% of the slider rect.
mark slider
read -r x0 y0 x1 y1 < <(awk -F'\t' '$1 == "Slider" { print $3, $4, $5, $6; exit }' "$OUT/rects.tsv")
kx=$(((x0 + x1) / 2))
ky=$(((y0 + y1) / 2))
"$S" drag "$kx" "$ky" $((kx + 150)) "$ky"
expect_log 'ValueChanged.*role: Slider.*value: (5[1-9]|[6-9][0-9]|100)'
settle
"$S" shot 03

# 5. Text input: type, bracketed paste, Backspace, arrows.
mark typing
read -r x y < <(ctr rects.tsv role=TextInput)
"$S" click "$x" "$y"
"$S" type kitty
expect_log 'role: TextInput, text_value: "kitty"'
settle
"$S" shot 04a
mark paste
"$S" send '\e[200~ pasted\e[201~'
expect_log 'role: TextInput, text_value: "kitty pasted"'
mark keys
"$S" key BackSpace
expect_log 'role: TextInput, text_value: "kitty paste"'
"$S" key Left Left Left Left Left Left
"$S" type _
expect_log 'role: TextInput, text_value: "kitty_ paste"'
settle
"$S" shot 04b

# 6. Scroll the list, click the first visible row.
read -r x y < <(ctr rects.tsv "Item 4")
"$S" move "$x" "$y"
settle
"$S" shot 04
mark wheel
"$S" wheel "$x" "$y" down 3
settle 1
"$S" shot 05
read -r lx0 ly0 lx1 ly1 < <(awk -F'\t' '$2 == "Item 1" { print $3, $4, $5, $6; exit }' "$OUT/rects.tsv")
LIST_CROP="600x$((8 * 26))+0+$ly0"
d=$(scripts/imgdiff.sh "$OUT/04.png" "$OUT/05.png" "$LIST_CROP")
check "wheel scrolled the list ($d px changed in list region)" test "$d" -gt 1000
read -r x y < <(ctr rects.tsv "Item 1")
"$S" click "$x" "$y"
expect_log 'role: Button, label: "Item '
picked=$(grep -o 'Clicked(WidgetInfo { role: Button, label: "Item [0-9]*"' "$LOG" | tail -1 | grep -o 'Item [0-9]*' || true)
check "first visible row after scrolling is not Item 1 (clicked: ${picked:-none})" test -n "$picked" -a "$picked" != "Item 1"
settle
"$S" shot 06

# 7. Open Advanced, open the Theme combo box and pick Light.
mark combo
read -r x y < <(ctr rects.tsv Advanced)
"$S" click "$x" "$y"
expect_log 'label: "Advanced"'
settle
read -r x y < <(ctr rects_adv.tsv role=ComboBox)
"$S" click "$x" "$y"
settle
"$S" shot 07a
read -r x y < <(ctr rects_theme.tsv Light)
"$S" click "$x" "$y"
expect_log 'label: "Light"'
settle
"$S" shot 07

# 8. About window: open, then drag by its title bar.
mark about
read -r x y < <(ctr rects_about.tsv "About…")
"$S" click "$x" "$y"
expect_log 'label: "About…"'
settle
"$S" shot 08a
read -r wx0 wy0 wx1 wy1 < <(awk -F'\t' '$1 == "Window" && $2 == "About" { print $3, $4, $5, $6; exit }' "$OUT/rects_about.tsv")
tx=$(((wx0 + wx1) / 2))
ty=$((wy0 + 19))
mark drag
"$S" drag "$tx" "$ty" $((tx + 400)) $((ty + 250))
settle
mark drag_end
"$S" shot 08b
d=$(scripts/imgdiff.sh "$OUT/08a.png" "$OUT/08b.png" "120x30+$((tx - 60))+$((ty - 15))")
check "About title moved away from its old position ($d px changed)" test "$d" -gt 100
d=$(scripts/imgdiff.sh "$OUT/08a.png" "$OUT/08b.png" "120x30+$((tx + 340))+$((ty + 235))")
check "About title arrived at the new position ($d px changed)" test "$d" -gt 100

# 8b. A long drag (60 moves, 16 ms apart) back towards the left, to measure frame rate.
mark drag60
"$S" drag $((tx + 400)) $((ty + 250)) $((tx + 100)) $((ty + 200)) 60 0.016
settle
mark drag60_end
"$S" shot 08c

# 9. Hover Reset, which may dirty at most 4 tiles per frame, then idle.
"$S" move 1000 760
settle 1.5
mark hover
read -r x y < <(ctr rects_about.tsv Reset)
"$S" move "$x" "$y"
settle 1.5
mark hover_end
n0=$(awk '$1 == "hover" { print $2 }' "$OUT/marks.txt")
hover=$(tail -n +"$((n0 + 1))" "$LOG" | grep '^\[stats\]' | grep -v ' dirty=0 ' || true)
echo "hover frames:"
echo "$hover" | sed 's/^/    /'
maxd=$(echo "$hover" | grep -o ' dirty=[0-9]*' | cut -d= -f2 | sort -n | tail -1)
maxb=$(echo "$hover" | grep -o 'pty_bytes=[0-9]*' | cut -d= -f2 | sort -n | tail -1)
check "hover: max dirty tiles per frame ${maxd:-none} <= 4" test -n "$maxd" -a "${maxd:-99}" -le 4
if [[ ${ETUI_TRANSPORT:-shm} == shm ]]; then
  check "hover: max pty bytes per frame ${maxb:-none} < 1000" test -n "$maxb" -a "${maxb:-99999}" -lt 1000
else
  echo "INFO  hover: max pty bytes per frame (direct) = ${maxb:-none}"
fi
"$S" move 1000 760
settle 1.5
mark idle
s0=$(grep -c '^\[stats\]' "$LOG")
c0=$(awk '{ print $14 + $15 }' "/proc/$PID/stat")
sleep 10
s1=$(grep -c '^\[stats\]' "$LOG")
c1=$(awk '{ print $14 + $15 }' "/proc/$PID/stat")
check "idle: $((s1 - s0)) passes in 10 s (want 0)" test "$((s1 - s0))" -eq 0
check "idle: $((c1 - c0)) CPU ticks in 10 s (want <= 2)" test "$((c1 - c0))" -le 2
"$S" shot 09

# 10. Ctrl+Q quits, and the terminal is restored.
mark quit
"$S" key ctrl+q
for _ in $(seq 30); do
  [[ -s $OUT/after.txt ]] && grep -q probe_ms "$OUT/after.txt" && break
  sleep 0.2
done
settle 0.5
"$S" shot 10
check "demo exited 0 ($(cat "$OUT/exit.txt" 2>/dev/null))" grep -qx 'exit=0' "$OUT/exit.txt"
for kv in kbd_flags=0 mode_1002=2 mode_1003=2 mode_1006=2 mode_1016=2 mode_1004=2 mode_2004=2 \
  mode_2048=2 mode_1049=2 mode_25=1 termios_icanon=1 termios_echo=1; do
  check "after exit: $kv" grep -qx "$kv" "$OUT/after.txt"
done
check "no /dev/shm/etui-* left" test "$(find /dev/shm -maxdepth 1 -name 'etui-*' | wc -l)" -eq 0
check "no gfx errors" test "$(grep -c '^\[gfx-error\]' "$LOG")" -eq 0

# Per-interaction summary from the [stats] lines between marks.
echo
echo "section       passes  frames  tiles   payload_B   pty_B  max_pty_B  span_s  enc_fps"
awk '
  FNR == NR { name[++n] = $1; line[n] = $2; next }
  /^\[stats\]/ {
    s = 0; for (i = n; i >= 1; i--) if (FNR > line[i]) { s = i; break }
    if (!s) next
    split($2, tt, "="); t = tt[2]
    passes[s]++
    if (match($0, / dirty=[0-9]+/)) d = substr($0, RSTART + 7, RLENGTH - 7) + 0; else d = 0
    if (d > 0) {
      frames[s]++; tiles[s] += d
      match($0, /payload=[0-9]+/); pay[s] += substr($0, RSTART + 8, RLENGTH - 8)
      match($0, /pty_bytes=[0-9]+/); b = substr($0, RSTART + 10, RLENGTH - 10) + 0
      pty[s] += b; if (b > mx[s]) mx[s] = b
      if (!(s in t0)) t0[s] = t; t1[s] = t
    }
  }
  END {
    for (i = 1; i <= n; i++) {
      span = (i in t0) ? t1[i] - t0[i] : 0
      printf "%-12s %7d %7d %6d %11d %7d %10d %7.2f %8s\n", name[i], passes[i], frames[i], tiles[i],
        pay[i], pty[i], mx[i], span, (span > 0 ? sprintf("%.1f", (frames[i] - 1) / span) : "-")
    }
  }' "$OUT/marks.txt" "$LOG" | tee "$OUT/summary.txt"

echo
if ((FAILS)); then
  echo "$FAILS check(s) FAILED"
  exit 1
fi
echo "all checks passed"

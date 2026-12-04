# How etui-kitty works

etui-kitty runs an egui app inside the kitty terminal. It rasterises egui on the CPU at the
terminal's pixel size, redraws only the parts of the picture that changed, and sends only
those to kitty as images.

```
your UI: FnMut(&mut egui::Ui), or an App
   │  ctx.run_ui(RawInput)                       etui-core   driver.rs
   ▼
egui::FullOutput (shapes, textures, platform output)
   │  compare with the shapes drawn last         etui-kitty  canvas.rs
   ▼
tiles to redraw
   │  tessellate, rasterise on the CPU           etui-kitty  raster.rs
   ▼
RGBA framebuffer, as large as the terminal's text area
   │  hash the redrawn tiles, compare            etui-kitty  damage.rs
   ▼
dirty tiles
   │  one kitty image per tile                   etui-kitty  encode.rs, transport.rs
   ▼
writer thread → /dev/tty                         etui-core   writer.rs
```

Input goes the other way: bytes from `/dev/tty` are parsed into terminal events
(`input/parser.rs`), translated into `egui::Event`s (`input/translate.rs`), and handed to the
next pass.

## Crates

| Crate | What it holds |
|---|---|
| `etui-core` | Everything that is not specific to kitty graphics: the terminal session, the capability probe, the input parser, the egui event translator, the frame loop, and the `Renderer` trait a backend implements. |
| `etui-kitty` | `KittyRenderer`, which implements `Renderer` with the kitty graphics protocol, plus the `run` and `run_app` entry points. |

`etui-core` modules:

| Module | Role |
|---|---|
| `tty` | Raw mode, alternate screen, terminal modes, and the restore path. |
| `signals` | SIGWINCH becomes a resize; SIGTERM, SIGINT and SIGHUP become a clean quit. |
| `probe` | One batch of queries at startup that finds out what the terminal supports. |
| `input` | Byte parser, key tables, and translation to egui events. |
| `driver` | `Geometry`, `RunOptions`, the `Renderer` trait and the frame loop. |
| `writer` | The thread that writes frames to the terminal. |
| `platform` | egui's platform output: clipboard copy and pointer shape. |
| `app` | The `App` trait. |

## The frame loop

`driver::run_app` is event-driven. It sleeps until one of these happens:

- input arrives;
- egui asks for a repaint (`request_repaint`, an animation, a blinking text cursor);
- the terminal is resized, or a signal arrives;
- the writer finishes a frame;
- a deadline set by the renderer passes.

An app that is doing nothing runs no passes and uses no CPU.

A pass builds a `RawInput` (screen size in points, time, focus, the queued events), calls
`ctx.run_ui`, handles the platform output, and gives the `FullOutput` to
`Renderer::render`. The next pass is scheduled from egui's `repaint_delay`. Passes are capped
at `RunOptions::max_fps` (60 by default); an `App` can ask for a longer interval with
`frame_interval`.

Rendering and writing are decoupled. The driver asks the renderer to encode only when the
writer thread is idle. While a frame is being written, later passes keep adding to the set of
dirty tiles, so the next frame always carries the newest state and a slow terminal never
builds a queue.

One detail matters for correctness. kitty can deliver several mouse reports in one read, and
egui handles a pointer release badly when it shares a pass with motion or with its own press
(a drag loses its last step, a slider jumps, a press is never seen as held). `release_split`
cuts the event list so that a release gets a pass of its own.

## The terminal session

`TtySession::enter` opens `/dev/tty`, switches to raw mode and the alternate screen, and hides
the cursor. It also redirects file descriptors 1 and 2 for the life of the session, because a
stray `println!` would otherwise land in the middle of an escape sequence. They go to the file
named by `ETUI_LOG`, or to `/dev/null` when it is unset. Inside a session, `eprintln!` is the
logger.

The session then turns on:

- mouse reporting (1002, 1003, 1006), focus events (1004) and bracketed paste (2004);
- the kitty keyboard protocol with all five enhancement flags (`CSI > 31 u`), pixel mouse
  coordinates (1016) and in-band resize reports (2048), each only when the probe says the
  terminal supports it.

### Restoring the terminal

The terminal is restored when the session is dropped, on a panic (through a panic hook), and
on SIGTERM, SIGINT or SIGHUP. All three use one code path, `tty::emergency_restore`:

1. Write the restore sequence (delete all images, turn the modes off, leave the alternate
   screen), followed by a DA1 query (`CSI c`) as a fence.
2. Wait for the DA1 reply. A terminal answers DA1 only after it has processed everything
   before it, so the reply means every earlier image command has been read.
3. Restore termios, run the registered cleanups (unlink shared memory that was never read),
   and put file descriptors 1 and 2 back.

Without the fence, a late error reply from kitty would be echoed onto the user's shell prompt.

The restore runs once. A second caller (a second signal, a panic during restore) waits for
the first to finish. The writer checks a flag before every 64 KB piece, so it stops as soon
as a restore begins, and the restore closes a half-written escape sequence first.

Every wait is bounded. If the terminal has stopped reading, the restore gives up on the
escape sequences after 500 ms and still restores termios, which is a kernel setting.

## The capability probe

`probe::probe` sends one batch of queries and reads replies until its own DA1 fence or a
500 ms timeout:

- XTVERSION (which terminal this is);
- the renderer's own queries (for kitty: one graphics query per transport);
- DECRQM for modes 2026, 2048 and 1016;
- the kitty keyboard flags (`CSI ? u`);
- text area and cell size in pixels (`CSI 14 t`, `CSI 16 t`);
- an OSC 22 query (pointer shapes).

The graphics queries use image ids that are unique to the process. A DA1 reply counts as the
fence only after those ids were answered, so replies addressed to an earlier, killed instance
are discarded.

## Input

`input/parser.rs` is a byte-level parser written for this project. It never stalls: anything
it does not know is dropped. It handles:

- kitty keyboard reports (`CSI … u`) with event types, alternate keys and associated text;
- legacy key encodings, with a 50 ms timeout to tell a lone Esc from the start of a sequence;
- SGR mouse reports in cells (1006) and in pixels (1016);
- bracketed paste, capped at 4 MiB (a larger paste is dropped, never typed in as keys);
- focus and in-band resize reports;
- replies to queries: kitty graphics (APC), DECRPM, DA1, XTVERSION, OSC 22, `CSI … t`.

A tested invariant: feeding the parser one byte at a time gives the same events as feeding it
the whole buffer.

`input/translate.rs` turns those events into `egui::Event`s. The parts that are not obvious:

- Modifiers are sent as `Event::ModifiersChanged`, which egui requires.
- Ctrl+C and Ctrl+X become `Copy` and `Cut`. Bracketed paste becomes `Paste`. Ctrl+V pastes
  the text the app last copied, because a terminal does not paste on Ctrl+V.
- Legacy key encodings never report a release, so one is synthesised.
- If the terminal reports motion with no button held while a press is outstanding, the lost
  release is emitted first, so a drag cannot get stuck.
- Mouse coordinates in pixel mode are 0-based in kitty. Other terminals are assumed to be
  1-based.

## Platform output

`platform.rs` handles two things from egui's `PlatformOutput`: copied text goes to the system
clipboard with OSC 52, and the cursor icon becomes a pointer shape with OSC 22 (sent only
when it changes). A `ViewportCommand::Close` on the root viewport ends the loop. Other
commands, such as opening a URL, are ignored.

## The `Renderer` trait

A backend implements `etui_core::Renderer`:

| Method | Called |
|---|---|
| `probe_queries`, `probe_gfx_ids`, `probe_result` | At startup: add queries to the probe batch, then accept or reject the terminal. |
| `configure` | At startup and after every resize, with the new `Geometry`. |
| `render` | After every pass: rasterise and record damage. |
| `has_damage`, `encode`, `trailer` | When the writer is idle: write all damage into one buffer. |
| `ready_for_pass`, `wake_at` | Backpressure: hold passes back while the terminal is behind, and ask to be woken at a time. |
| `on_reply` | For every query reply the parser sees. |
| `teardown_bytes`, `shutdown` | At exit. |

## The kitty renderer

### Rasterising

`raster.rs` wraps [`hdrshot-egui-backend`], a CPU renderer for egui. A redraw fills the
framebuffer with the panel colour (or the underlay, below) and draws egui's tessellated
shapes over it. The result is opaque premultiplied RGBA, which is what kitty's `f=32`
expects.

After tessellation, meshes with a non-finite span or spanning more than 4096 px are
clipped to canvas-aligned rectangles. Each rectangle is at most 4092 px per side,
leaving room for a one-pixel margin and rounding while keeping the rasteriser at full
subpixel precision. Clipping interpolates vertex colours and texture coordinates.
When both redraws clip a mesh, they use the same rectangle boundaries and apply their
own pixel clips.

A clipped mesh is not drawn exactly like the unclipped one. In the clipping test, text and
anti-aliased geometry differed by at most 2 of 255 per channel, but one pixel of a long
thin anti-aliased line has been seen off by 4 of 255. Where clipping adds vertices to a
hard diagonal edge, the rasteriser quantises them independently, which can move the edge
by a whole pixel in places.

[`hdrshot-egui-backend`]: https://crates.io/crates/hdrshot-egui-backend

### Partial redraw

egui hands over every shape on every pass and does not say what changed. `canvas.rs` keeps
the shapes it drew last and compares the new list with them:

1. Shapes that are equal at the start and at the end of both lists are left out. What
   remains in the middle is paired by position when nothing was added or removed, and is
   taken as changed altogether otherwise.
2. Each changed shape, old and new, marks the tiles it can reach: its clip rectangle
   intersected with its bounds, plus a margin for anti-aliasing.
3. The marked tiles are merged into rectangles. Each rectangle is filled with the
   background again, and every shape that reaches it is drawn again, clipped to it.
4. Only the marked tiles are hashed.

A pixel outside the marked tiles is covered by the same shapes in the same order as
before, so it keeps its colour. The cost of a pass follows the size of the change, not the
size of the window.

A pass that marks no tile is skipped: no raster, no hashing. egui asks for several
follow-up passes after most input, and nearly all of them end here.

The whole canvas is redrawn when the shapes are not the only thing that differs: after a
resize, and when the scale, the panel colour, the tessellation options, the underlay's
generation or the font atlas change. A change to any other texture redraws the shapes that
use it.

Two things in egui 0.37 need care, and `tests/partial_redraw.rs` checks both on every
shape it sees:

- A text shape's bounds do not include the selection highlight. The bounds of its rows do,
  so those are used.
- A very sharp corner of a closed outline (`Path`, `Band` and the two Bézier shapes) is
  drawn arbitrarily far outside the shape's bounds, and egui's own culling trusts those
  bounds. Such a shape is tessellated to find where it draws, and it keeps its own clip
  rectangle when a region is redrawn.

A partial redraw can differ from a full one by rounding. The rasteriser interpolates
colours and texture coordinates in steps from where it starts on a triangle, and the edge
of a redrawn rectangle moves that start. In the tests, the difference was at most 2 of
255 per channel along long anti-aliased edges, and partial redraws sent 0 to 3% more tiles
than full redraws. egui can batch fewer shapes in a partial redraw, so a mesh may be
clipped in only one of the redraws, with the differences described under
[Rasterising](#rasterising): 4 of 255 seen on one pixel of a long thin line, and a whole
pixel in places along a hard diagonal edge.

`ETUI_PARTIAL=0` turns partial redraw off: every pass that changes something redraws the
whole canvas.

### Tiles and damage

The canvas is cut into tiles of about 128 px, aligned to character cells. After a raster,
each redrawn tile is hashed with xxh3 and compared with its last hash. With 16 or more
redrawn tiles the hashing runs on several threads (see [Threads](#threads)); the
comparison always runs on the calling thread. Tiles that changed are marked dirty, and the
set keeps growing until the next encode. A tile can be redrawn and come out the same,
because tiles are marked by the bounds of what changed; the hash keeps it from being sent.

Each tile is its own kitty image with a fixed id. To update a tile, the renderer moves the
cursor to the tile's cell and sends the image again with the same image and placement ids;
kitty replaces it in place:

```
CSI row ; col H
APC G a=T, f=32, s=<w>, v=<h>, i=<tile id>, p=1, C=1, q=1, … ; <payload> ST
```

A frame is all dirty tiles in one buffer, wrapped in a synchronized update (`CSI ? 2026 h`
… `CSI ? 2026 l`).

After a resize, `configure` deletes every image (`a=d,d=A`) and rebuilds the tile grid.
Nothing is sent until the next raster, so the blank framebuffer never reaches the screen.

### Transports

| Transport | How pixels reach kitty | When |
|---|---|---|
| `shm` (`t=s`) | Each tile is written to a new POSIX shared memory object named `/etui-<pid>-<seq>`. The escape sequence carries only the name. kitty unlinks each object after reading it. | kitty on the same machine. |
| `direct` (`t=d`) | The tile is compressed with zlib level 1 when that makes it smaller, base64-encoded, and sent inline in chunks of 4096 bytes. | Anything else, for example over SSH. |

The probe tries both and prefers `shm`. `ETUI_TRANSPORT=shm|direct` overrides the choice.

`<seq>` counts up across the whole process, so two renderers in one process never pick the
same name. Each name is recorded before its object is created. The exit cleanup runs after
the restore fence and closes the list of names, so that no object is created after it.
It then unlinks every object kitty never read, including one that is still being written.
If the terminal did not answer the fence (it has stalled), the cleanup leaves the unread
objects instead, for kitty to read if it resumes. An object created just as the cleanup
ran is unlinked by the thread that created it, which checks the list once more right after
creating it. A second signal, or a panic on a thread other than the main one, ends the
process right after the cleanup. A thread that is cut off then, between creating its
object and unlinking it, leaves that object behind: at most one object per thread.

If creating or writing a shared memory object fails, a half-written object is unlinked and
the tile is sent `direct` in the same frame, and so is every tile started after it. The
renderer then stays on `direct` and sends every tile again in the next frame, because kitty
may never read the objects that frame did write.

### Threads

Hashing the redrawn tiles and writing out the dirty ones are the two jobs whose cost grows
with the number of tiles. Writing a tile means copying it out of the framebuffer and then
writing its shared memory object, or compressing and base64-encoding it for `direct`. Both
jobs go through `par::chunks`, which cuts the list of tiles into one contiguous chunk per
thread, runs the first chunk on the calling thread and the others on scoped threads started
for that pass, and returns the results in tile order. The hashes are then compared, and the
escape sequences appended to the frame, on the calling thread, so a frame holds the same
bytes in the same order as with one thread (apart from the shared memory names).

A job is split only when it has 16 tiles or more: hashing counts the tiles the pass
redrew, writing counts the dirty tiles of the frame. A small change stays on the calling
thread; the hover in the measurements redraws and sends one or two tiles. A change over a
wider area can reach 16 tiles, a hover over a wide widget for example, and with
`ETUI_PARTIAL=0` every pass that changes something redraws and hashes the whole canvas.

The number of threads, counting the calling one, is `ETUI_THREADS`, or 4 when it is unset,
0 or not a number, and never more than the number of CPUs. `ETUI_THREADS=1` keeps all the
work on the calling thread. The renderer reads it once, when it is created.

The threshold comes from a measurement at 4K with 4 threads: hashing broke even at about
16 tiles and writing at about 4. At 16 tiles, hashing and writing to shared memory together
took 0.27 ms instead of 0.48 ms on one thread.

### Backpressure

`pacing.rs` follows every frame that carried pixels with a small graphics query. kitty
answers it only after it has processed the frame. At most two frames may be unanswered
(`ETUI_ACK_MAX`); further passes wait, while input keeps accumulating. `ETUI_ACK=0` turns
this off. A terminal that never answers turns it off by itself after three timeouts of one
second.

### Underlay

An app that draws its own pixels (a canvas, a video frame) can implement `Underlay`. The
renderer copies those pixels into the framebuffer and rasterises egui on top. The underlay
reports a generation number, so an unchanged underlay under unchanged shapes still skips the
pass, and a change in the UI over an unchanged underlay copies only the tiles it redraws.
A new generation redraws the whole canvas.

### Two workarounds

- **First-frame nudge.** kitty 0.47.4 sometimes did not display the first full frame after
  startup or a resize until something else was written. The renderer follows such a frame
  with a cursor move 150 ms later. This was seen under Xvfb and has not been checked on a
  real display or on newer kitty versions.
- **Graphics errors.** If kitty reports an error for an image, the renderer marks every tile
  dirty and sends them again, at most once per second.

## Environment variables

`etui_kitty::run` reads its options from the environment. `run_app` takes a `RunOptions`,
which can be built with `RunOptions::from_env()` or by hand.

| Variable | Effect |
|---|---|
| `ETUI_LOG=path` | Write the log, and anything the app prints, to this file. Unset: discarded. |
| `ETUI_STATS=1` | Log one `[stats]` line per pass. |
| `ETUI_LOG_EVENTS=1` | Log every terminal input event and egui output event. This includes typed text. |
| `ETUI_LOG_ACKS=1` | Log every pacing reply and its round-trip time. |
| `ETUI_TRANSPORT=shm\|direct` | Override the transport the probe chose. |
| `ETUI_SCALE=1.5` | Points-to-pixels scale. The default is the cell height divided by 17. |
| `ETUI_KBD=legacy` | Do not turn on the kitty keyboard protocol. |
| `ETUI_MAX_FPS=60` | Cap on passes per second. |
| `ETUI_ACK=0`, `ETUI_ACK_MAX=2` | Turn pacing off, or change how many frames may be unanswered. |
| `ETUI_PARTIAL=0` | Redraw the whole canvas on every pass that changes something. |
| `ETUI_THREADS=4` | Threads that hash and write tiles, counting the calling one, at most one per CPU. Unset, `0` or not a number: 4. `1`: no extra threads. |

## Measurements

These were measured on 2026-10-23, on an early version that had neither pass skipping nor
pacing. The machine was a Ryzen 7 7735HS running Linux 6.18, with kitty 0.47.4 under Xvfb.
Another build was running at the same time, so read the timings as ±50%.

Headless (`render_png --bench`, release build). "Hover" is the pointer moving onto a button.

| Canvas | Scale | Tiles | Raster | Tile hashing | Hover: dirty tiles | Hover: bytes after zlib |
|---|---|---|---|---|---|---|
| 1280×798 | 1.12 | 60 | 0.50–0.56 ms | 0.23–0.25 ms | 1 | 3,341 |
| 1917×1071 | 1.0 | 128 | 0.90 ms | 0.56–0.70 ms | 2 | 7,433 |
| 3834×2142 | 2.0 | 496 | 4.8–5.1 ms | 3.6–3.7 ms | 2 | 4,741 |

In kitty at 1280×798, bytes written to the terminal per interaction:

| Interaction | `shm` | `direct` |
|---|---|---|
| First frame (60 tiles) | 4,509 B (4.09 MB through shared memory) | 56,624 B |
| Hover a button | 1 tile, 93 B | 1 tile, 4,874 B |
| Keypress in a text field | 2 tiles, 171 B | 2 tiles, 5.9–6.7 KB |
| Text cursor blink | 1 tile every 500 ms, 93 B | 1 tile, about 4.7 KB |
| Dragging a window, 60 moves at 16 ms | 52 frames/s, at most 801 B per frame | 37–51 frames/s, at most 27.5 KB per frame |
| Idle, nothing focused | 0 passes and 0 CPU ticks in 10 s | Same |

A pass cost 1–4 ms in total at this size.

### Partial redraw

Measured on 2026-12-03 on the same machine with `render_png --bench` (partial redraw) and
`render_png --bench --full` (the whole canvas on every pass), release build. The pass is the
pointer moving onto a button, which changes one or two tiles. Times are medians of 20.

| Canvas | Tiles | Redrawn | Raster | Tile hashing | Whole canvas: raster | Whole canvas: hashing |
|---|---|---|---|---|---|---|
| 1280×798 | 60 | 1 | 0.06 ms | 0.004 ms | 0.48 ms | 0.22 ms |
| 1917×1071 | 128 | 2 | 0.13 ms | 0.008 ms | 0.65 ms | 0.47 ms |
| 3834×2142 | 496 | 2 | 0.06 ms | 0.008 ms | 4.6 ms | 3.4 ms |

Comparing the shapes took about 0.001 ms and tessellating about 0.01 ms in every row. The
same tiles are sent either way.

A pass that changes the whole canvas still costs the whole canvas, and at 4K most of that
is not the raster. Writing all 496 tiles to shared memory took 16–21 ms: 3.5–4 ms to copy
them out of the framebuffer and 13–17 ms in `write(2)`, where the kernel allocates the
pages of each new object. In a trial, writing them from four threads took about 6 ms and
from eight about 4 ms. The renderer wrote them on one thread at that point; the next
section measures writing them on several.

### Hashing and writing on several threads

Measured on 2026-12-03 on the same machine with `render_png --bench`, release build.
"Before" is the code from before the work was split over threads, "after" is the default of
4 threads. The whole-canvas pass redraws, hashes and writes every tile, as scrolling a full
view does. The hover rows are the hover from the table above: hashing is timed in the pass
in which the pointer moved, writing for the tiles that were dirty once the hover had
settled. Both stay on the calling thread in both versions. Writing to shared memory
includes creating the objects; the benchmark unlinks them afterwards without reading them.

Each figure is the median of 28 to 30 runs of the benchmark, and each run gives the median
of 20 passes. The runs of the two versions were interleaved. Other builds were running at
times (load average 0.5 to 3), and the slowest single runs took up to 4.4 times the median.

A pass that redraws the whole canvas:

| Canvas | Tiles | Raster (unchanged) | Hashing | Writing, `shm` | Writing, `direct` |
|---|---|---|---|---|---|
| 1280×798 | 60 | 0.51 ms | 0.22 → 0.17 ms | 1.68 → 0.80 ms | 1.25 → 0.57 ms |
| 1917×1071 | 128 | 0.87 ms | 0.50 → 0.26 ms | 3.89 → 1.55 ms | 2.61 → 1.08 ms |
| 3834×2142 | 496 | 5.5 ms | 3.76 → 1.72 ms | 17.4 → 5.76 ms | 10.7 → 3.36 ms |

The hover pass:

| Canvas | Dirty tiles once settled | Hashing, first pass | Writing them, `shm` | Writing them, `direct` |
|---|---|---|---|---|
| 1280×798 | 1 | 0.004 → 0.004 ms | 0.029 → 0.029 ms | 0.049 → 0.051 ms |
| 1917×1071 | 2 | 0.008 → 0.009 ms | 0.055 → 0.055 ms | 0.106 → 0.107 ms |
| 3834×2142 | 2 | 0.008 → 0.008 ms | 0.056 → 0.057 ms | 0.077 → 0.080 ms |

With 8 threads (`ETUI_THREADS=8`, 16 runs), the 4K canvas took 1.09 ms to hash, 3.76 ms to
write to shared memory and 2.48 ms to write `direct`.

With `ETUI_THREADS=1` the new code was as fast as the old within the noise, except when
writing the 1280×798 canvas to shared memory: 2.55 ms instead of 1.68 ms. That depends on
where the tile buffer happens to lie in memory, not on the threads. The kernel copies each
tile into page-aligned memory, and the same pass took about 2.5 ms from a buffer that
started 16 bytes before a page boundary and about 1.6 ms from one at another offset. The
old code kept one buffer for the life of the process and was exposed in the same way; in
these runs its buffer happened to lie well. In a trial, a page-aligned buffer took 1.57 ms.

## Limitations

- **Linux and kitty only.** Development and testing used kitty 0.47.4 on Linux. Other
  terminals that implement the kitty graphics protocol, and macOS, are untested. On a
  terminal without the protocol the app exits with
  `etui: terminal does not support the kitty graphics protocol`.
- **No tmux or other multiplexers.** They do not pass kitty graphics through.
- **Closures and `App` only.** An `eframe::App` cannot be run as it is. There is one
  viewport, and no IME support.
- **Text is pixels.** It is drawn in egui's fonts, not the terminal's, and the terminal's
  own text selection does not see it.
- **Fonts.** egui's default fonts have no CJK glyphs, so CJK text shows as boxes unless the
  app installs a font. Emoji need egui's `monochrome_emoji_fonts` feature, because there is
  no platform font provider.
- **A change that covers the canvas costs the whole canvas.** Scrolling a list that fills
  the window, dragging a large window and resizing redraw, hash and send every tile. At 4K
  that is about 5.5 ms to rasterise on one thread, then about 1.7 ms to hash and 6 ms to
  write the tiles to shared memory on 4 threads (3.4 ms for `direct`).
- **Clipping a wide mesh changes a few pixels.** A mesh more than 4096 px across is drawn
  in clipped pieces, and a partial and a full redraw can clip different meshes because
  egui batches shapes differently. In the tests, text and anti-aliased geometry differed
  by at most 2 of 255 per channel. One pixel of a long thin line has been seen off by 4 of
  255, and a hard diagonal edge (no feathering) can move by a whole pixel in places.
- **`direct` is heavy.** It writes about 50 times the bytes of `shm`. Scrolling and window
  drags reach 25–40 KB per frame, which is fine locally and slow over a thin SSH link.
- **Size caps.** Cells are capped at 128 px and the canvas at 8192 px per side. A larger
  terminal uses fewer columns or rows.
- **SIGKILL** cannot be caught, so it leaves the terminal in raw mode on the alternate
  screen. Run `reset`.
- **A terminal that has stopped reading** (a stopped kitty, a stalled SSH link) gets a
  best-effort restore: termios is restored, the escape sequences are not sent, and the
  terminal shows the last frame until `reset`.
- **Unterminated paste.** A bracketed paste with no end marker after 2 s is given up and its
  bytes are read as ordinary input. A very large paste over a slow link can hit this.
- **Legacy keyboard mode** (`ETUI_KBD=legacy`): some Alt chords are read as the start of an
  escape sequence and swallow the following text, and Ctrl+- and Ctrl+= arrive as plain
  characters.
- **Fast double clicks.** egui collapses clicks less than about 25 ms apart.

## Testing

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

The unit tests cover the parser (with byte sequences recorded from kitty), the translator,
geometry, the restore sequence, tiles, encoders, the shared memory round trip, pacing and
the rasteriser. For the threads they check that several threads give the same hashes and
the same bytes as one, that a shared memory failure in the middle of a threaded frame still
sends every tile and falls back to `direct`, and that once the exit cleanup has run while
four threads were writing objects, none is left and none can be created. The tests that
create shared memory objects take turns, so that each can tell which names come next.

`tests/partial_redraw.rs` drives egui's own demo, and a second UI made of the awkward cases,
through a few hundred passes of scripted input. It paints every pass twice, with partial
redraws and with full ones, and compares the two framebuffers. It also tessellates every
shape on its own and checks that the triangles lie inside the area the shape is assumed to
reach. It takes about half a minute in a debug build.

`render_png` renders the `demo` example without a terminal, through the same rasteriser and
tile grid:

```
cargo run --release -p etui-kitty --example render_png -- --out frame.png
cargo run --release -p etui-kitty --example render_png -- --bench
cargo run --release -p etui-kitty --example render_png -- --bench --full
```

`--full` redraws the whole canvas on every pass, as `ETUI_PARTIAL=0` does.

`--bench` prints a second table that times hashing and writing the tiles over both
transports, for the hover pass and for a pass that redraws every tile. It uses as many
threads as the renderer would, so `ETUI_THREADS=1` gives the one-thread figures. Its shared
memory objects are unlinked after each pass without being read.

The scripts in `scripts/` drive a real kitty under Xvfb. They need Xvfb, kitty, ImageMagick 7
and xdotool (taken from `nix shell nixpkgs#xdotool` when it is not on `PATH`). They only use
X display `:101`; set `KX_DISPLAY` to change it.

| Script | What it does |
|---|---|
| `kitty-xvfb.sh` | Starts Xvfb and kitty, then takes screenshots and sends clicks, drags, keys and text. Run it with no arguments for the command list. |
| `scenario-demo.sh` | Runs the `demo` example through a full interaction (buttons, a slider, text, paste, scrolling, a combo box, dragging a window, quit). It compares screenshots with the headless render and checks the log. |
| `teardown-matrix.sh` | Leaves the demo in every way (Quit, Ctrl+Q, Ctrl+C, a panic, SIGTERM, two signals at once, a panic in the middle of a frame) and checks that the terminal is fully restored each time, using the `etui-probe` example. |
| `imgdiff.sh` | Counts the pixels that differ between two images. |

The scripts write their logs and screenshots to `KX_OUT` (default `target/kx`), and
`scenario-demo.sh` deletes that directory at the start of every run. Keep the path short: the
kitty control socket is created inside it, and a unix socket path is limited to about 100
bytes.

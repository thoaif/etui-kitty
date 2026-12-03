# How etui-kitty works

etui-kitty runs an egui app inside the kitty terminal. It rasterises egui on the CPU at the
terminal's pixel size, finds the parts of the picture that changed, and sends only those to
kitty as images.

```
your UI: FnMut(&mut egui::Ui), or an App
   │  ctx.run_ui(RawInput)                       etui-core   driver.rs
   ▼
egui::FullOutput (shapes, textures, platform output)
   │  tessellate, rasterise on the CPU           etui-kitty  raster.rs
   ▼
RGBA framebuffer, as large as the terminal's text area
   │  hash cell-aligned tiles, compare           etui-kitty  damage.rs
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

`raster.rs` wraps [`hdrshot-egui-backend`], a CPU renderer for egui. Each pass fills the
framebuffer with the panel colour (or the underlay, below) and draws egui's tessellated
shapes over it. The result is opaque premultiplied RGBA, which is what kitty's `f=32`
expects.

A pass is skipped before rasterising when it cannot change the picture: the shapes, the
scale and the underlay generation are the same as last time, and no texture changed. egui
asks for several follow-up passes after most input, and nearly all of them end here.

[`hdrshot-egui-backend`]: https://crates.io/crates/hdrshot-egui-backend

### Tiles and damage

The canvas is cut into tiles of about 128 px, aligned to character cells. After a raster,
each tile is hashed with xxh3 and compared with its last hash. Tiles that changed are marked
dirty, and the set keeps growing until the next encode.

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

The probe tries both and prefers `shm`. `ETUI_TRANSPORT=shm|direct` overrides the choice. If
writing a shared memory object fails, the renderer switches to `direct` and resends every
tile. Objects kitty never read are unlinked at exit, after the restore fence.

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
pass.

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
- **The whole canvas is rasterised and hashed** on every pass that changes something. That
  is 1–2 ms at 1280×798 and roughly 9 ms at 4K.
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
the rasteriser.

`render_png` renders the `demo` example without a terminal, through the same rasteriser and
tile grid:

```
cargo run --release -p etui-kitty --example render_png -- --out frame.png
cargo run --release -p etui-kitty --example render_png -- --bench
```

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

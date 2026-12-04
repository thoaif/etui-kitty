//! The event-driven driver. It enters the tty session and probes the terminal, then loops:
//! it takes input, calls `ctx.run_ui`, gives the output to the `Renderer` and submits the
//! encoded frame to the writer.

use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use egui::{Pos2, RawInput, Rect, ViewportId, vec2};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::termios::Winsize;

use crate::app::App;
use crate::input::{Parser, Reply, TermEvent, Translator};
use crate::platform::Platform;
use crate::probe::{Caps, probe};
use crate::tty::{ModeSet, TtySession};
use crate::writer::Writer;

pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
pub const SYNC_END: &[u8] = b"\x1b[?2026l";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub cols: u32,
    pub rows: u32,
    pub cell_w: u32,
    pub cell_h: u32,
    pub canvas_w: u32,
    pub canvas_h: u32,
    pub native_ppp: f32,
}

/// Upper bounds, so that a bogus size report cannot make us allocate a giant canvas.
pub const MAX_CANVAS_PX: u32 = 8192;
pub const MAX_CELL_PX: u32 = 128;

impl Geometry {
    /// Takes the pixel size from TIOCGWINSZ when it is plausible, otherwise from the
    /// `CSI 14t` and `16t` replies, otherwise from cells of 8×16 px. Cells are clamped to
    /// `MAX_CELL_PX`. The canvas is clamped to `MAX_CANVAS_PX` per side by using fewer
    /// columns or rows, so that tiles stay aligned with the real cells.
    pub fn new(ws: Winsize, caps: &Caps, scale: Option<f32>) -> Self {
        let cols = u32::from(ws.ws_col).max(1);
        let rows = u32::from(ws.ws_row).max(1);
        let (xp, yp) = (u32::from(ws.ws_xpixel), u32::from(ws.ws_ypixel));
        let (px_w, px_h) = if xp >= 2 * cols && yp >= 4 * rows {
            (xp, yp)
        } else if let Some((w, h)) = caps.text_area_px.filter(|&(w, h)| w > 0 && h > 0) {
            (w, h)
        } else if let Some((w, h)) = caps.cell_px.filter(|&(w, h)| w > 0 && h > 0) {
            (w * cols, h * rows)
        } else {
            eprintln!("[geometry] no pixel size from the terminal; assuming 8x16 cells");
            (8 * cols, 16 * rows)
        };
        let cell_w = (px_w / cols).clamp(1, MAX_CELL_PX);
        let cell_h = (px_h / rows).clamp(1, MAX_CELL_PX);
        let (all_cols, all_rows) = (cols, rows);
        let cols = cols.min(MAX_CANVAS_PX / cell_w);
        let rows = rows.min(MAX_CANVAS_PX / cell_h);
        if px_w / all_cols > MAX_CELL_PX
            || px_h / all_rows > MAX_CELL_PX
            || cols < all_cols
            || rows < all_rows
        {
            eprintln!(
                "[geometry] clamped implausible size {all_cols}x{all_rows} cells / {px_w}x{px_h} px"
            );
        }
        let native_ppp = match scale {
            Some(s) if s.is_finite() => s.clamp(0.5, 4.0),
            _ => cell_h as f32 / 17.0,
        };
        Self::from_cells(cols, rows, cell_w, cell_h, native_ppp)
    }

    pub fn from_cells(cols: u32, rows: u32, cell_w: u32, cell_h: u32, native_ppp: f32) -> Self {
        Self {
            cols,
            rows,
            cell_w,
            cell_h,
            canvas_w: cols * cell_w,
            canvas_h: rows * cell_h,
            native_ppp,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RenderStats {
    pub tess_ms: f64,
    pub raster_ms: f64,
    pub hash_ms: f64,
    /// Tiles that were drawn again in this pass.
    pub redrawn: usize,
    /// Tiles whose content changed in this pass.
    pub changed: usize,
    /// Getting the pixels under the UI, for example by repainting an app's canvas.
    pub underlay_ms: f64,
    /// Copying those pixels (or the panel colour) into the framebuffer.
    pub copy_ms: f64,
    /// Deciding whether the pass changed anything (comparing shapes).
    pub cmp_ms: f64,
    /// Nothing changed since the last raster, so the pass did no raster and no hashing.
    pub skipped: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct EncodeStats {
    pub tiles: usize,
    /// Pixel payload bytes (raw RGBA or zlib) before any base64.
    pub payload_bytes: usize,
    /// Bytes this encode adds to the pty.
    pub pty_bytes: usize,
    pub encode_ms: f64,
}

pub trait Renderer {
    /// Queries appended to the startup probe batch.
    fn probe_queries(&mut self) -> Vec<u8>;
    /// The image ids of the graphics queries in `probe_queries`. The probe uses them to
    /// tell our replies from stale ones.
    fn probe_gfx_ids(&self) -> Vec<u32> {
        Vec::new()
    }
    fn probe_result(&mut self, caps: &Caps) -> Result<(), String>;
    fn configure(&mut self, geom: &Geometry);
    /// Rasterises `out` and accumulates damage. Must clear `out.textures_delta`.
    fn render(
        &mut self,
        ctx: &egui::Context,
        out: &mut egui::FullOutput,
        geom: &Geometry,
    ) -> RenderStats;
    /// True when there is something to send. The driver checks it whenever it wakes up.
    fn has_damage(&self) -> bool;
    /// A time at which `has_damage` may become true without a new pass, for example for a
    /// delayed follow-up write. The driver wakes up then.
    fn wake_at(&self) -> Option<Instant> {
        None
    }
    /// Encodes all accumulated damage into `buf`. The driver calls it only when the writer
    /// is idle.
    fn encode(&mut self, buf: &mut Vec<u8>) -> EncodeStats;
    /// Appends bytes that follow a submitted frame, after `SYNC_END`, such as a query
    /// whose answer says the terminal has caught up.
    fn trailer(&mut self, _buf: &mut Vec<u8>) {}
    /// False while the terminal is too far behind. The driver then runs no pass, and
    /// input keeps accumulating, until this turns true again or `wake_at` passes.
    fn ready_for_pass(&mut self) -> bool {
        true
    }
    fn on_reply(&mut self, reply: &Reply);
    /// Bytes for the restore sequence, such as the command that deletes all images.
    fn teardown_bytes(&self) -> Vec<u8>;
    fn shutdown(&mut self);
}

/// An app's scale policy: geometry in, points-to-pixels scale out.
#[derive(Clone)]
pub struct ScaleFn(pub Arc<dyn Fn(&Geometry) -> f32 + Send + Sync>);

impl ScaleFn {
    pub fn new(f: impl Fn(&Geometry) -> f32 + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }
}

impl std::fmt::Debug for ScaleFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ScaleFn(..)")
    }
}

#[derive(Clone, Debug)]
pub struct RunOptions {
    /// The points-to-pixels scale. It overrides `scale_fn`.
    pub scale: Option<f32>,
    /// The app's own scale policy, which computes the scale from the geometry. Used when
    /// `scale` is unset.
    pub scale_fn: Option<ScaleFn>,
    pub legacy_kbd: bool,
    /// Where fds 1 and 2 go while the session is active, so prints can't corrupt the
    /// escape stream. `/dev/null` discards them.
    pub log: PathBuf,
    pub stats: bool,
    pub log_events: bool,
    pub max_fps: f32,
}

impl RunOptions {
    /// Options from the `ETUI_*` environment variables. Without `ETUI_LOG`, `log` is
    /// `/dev/null` and nothing is logged.
    pub fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let flag = |k: &str| var(k).is_some_and(|v| v != "0");
        Self {
            scale: var("ETUI_SCALE")
                .and_then(|v| v.parse().ok())
                .filter(|s: &f32| s.is_finite() && *s > 0.0),
            scale_fn: None,
            legacy_kbd: var("ETUI_KBD").is_some_and(|v| v == "legacy"),
            log: var("ETUI_LOG").map_or_else(|| PathBuf::from("/dev/null"), PathBuf::from),
            stats: flag("ETUI_STATS"),
            log_events: flag("ETUI_LOG_EVENTS"),
            max_fps: var("ETUI_MAX_FPS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(60.0f32)
                .max(1.0),
        }
    }
}

pub enum Wake {
    Input(Vec<TermEvent>),
    Repaint { pass_nr: u64, delay: Duration },
    Resize,
    Quit,
    WriterIdle,
}

/// The input thread gives up on an unterminated bracketed paste after this long (see
/// `Parser::abort_paste`).
const PASTE_TIMEOUT: Duration = Duration::from_secs(2);

/// The input thread. `stop` wakes it through a pipe in its poll set and joins it, so that
/// no thread is left reading the tty, and taking what the user types next, after `run_ui`
/// returns.
struct Reader {
    stop_tx: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
}

impl Reader {
    fn spawn(tty: std::fs::File, mut parser: Parser, tx: Sender<Wake>) -> io::Result<Self> {
        let (stop_rx, stop_tx) = rustix::pipe::pipe()?;
        crate::tty::READER_ACTIVE.store(true, Ordering::SeqCst);
        let thread = std::thread::Builder::new()
            .name("etui-reader".into())
            .spawn(move || {
                reader_loop(&tty, &stop_rx, &mut parser, &tx);
                crate::tty::READER_ACTIVE.store(false, Ordering::SeqCst);
            })?;
        Ok(Self {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        })
    }

    fn stop(&mut self) {
        if let Some(fd) = self.stop_tx.take() {
            let _ = rustix::io::write(&fd, b"x");
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn reader_loop(tty: &std::fs::File, stop: &OwnedFd, parser: &mut Parser, tx: &Sender<Wake>) {
    let mut buf = [0u8; 8192];
    let mut evs = Vec::new();
    let mut paste_since: Option<Instant> = None;
    loop {
        if parser.paste_pending() && paste_since.is_some_and(|t| t.elapsed() >= PASTE_TIMEOUT) {
            eprintln!(
                "[reader] bracketed paste not terminated within {PASTE_TIMEOUT:?}; parsing it as input (dropping it if over the size cap)"
            );
            parser.abort_paste(&mut evs);
            paste_since = None;
            if !evs.is_empty() && tx.send(Wake::Input(std::mem::take(&mut evs))).is_err() {
                return;
            }
            continue;
        }
        let timeout = if parser.esc_pending() {
            Some(Duration::from_millis(50))
        } else if parser.paste_pending() {
            let since = *paste_since.get_or_insert_with(Instant::now);
            Some(PASTE_TIMEOUT.saturating_sub(since.elapsed()))
        } else {
            None
        };
        let ts = timeout.map(|d| Timespec {
            tv_sec: d.as_secs() as _,
            tv_nsec: d.subsec_nanos().into(),
        });
        let mut fds = [
            PollFd::new(tty, PollFlags::IN),
            PollFd::new(stop, PollFlags::IN),
        ];
        match poll(&mut fds, ts.as_ref()) {
            Ok(0) => parser.flush_timeout(&mut evs),
            Ok(_) if !fds[1].revents().is_empty() => return,
            Ok(_) => match rustix::io::read(tty, &mut buf) {
                Ok(0) => {
                    let _ = tx.send(Wake::Quit);
                    return;
                }
                Ok(n) => parser.feed(&buf[..n], &mut evs),
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
                Err(e) => {
                    eprintln!("[reader] read error: {e}");
                    let _ = tx.send(Wake::Quit);
                    return;
                }
            },
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => {
                eprintln!("[reader] poll error: {e}");
                let _ = tx.send(Wake::Quit);
                return;
            }
        }
        if !parser.paste_pending() {
            paste_since = None;
        }
        if evs
            .iter()
            .any(|e| matches!(e, TermEvent::Reply(Reply::Da1(_))))
        {
            crate::tty::note_da1_seen();
        }
        if !evs.is_empty() && tx.send(Wake::Input(std::mem::take(&mut evs))).is_err() {
            return;
        }
    }
}

/// An in-band resize report is only a hint. The kernel's TIOCGWINSZ, which the terminal
/// sets before it reports, is used instead when it carries plausible pixel sizes.
fn pick_winsize(kernel: Option<Winsize>, report: Winsize) -> Winsize {
    match kernel {
        Some(k)
            if k.ws_col > 0
                && k.ws_row > 0
                && u32::from(k.ws_xpixel) >= 2 * u32::from(k.ws_col)
                && u32::from(k.ws_ypixel) >= 4 * u32::from(k.ws_row) =>
        {
            k
        }
        _ => report,
    }
}

fn winsize_from_report(rows: u16, cols: u16, ypx: u16, xpx: u16) -> Winsize {
    Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: xpx,
        ws_ypixel: ypx,
    }
}

/// The geometry for a window size under `opts`' scale policy.
fn geometry(ws: Winsize, caps: &Caps, opts: &RunOptions) -> Geometry {
    let mut g = Geometry::new(ws, caps, opts.scale);
    if opts.scale.is_none()
        && let Some(f) = &opts.scale_fn
        && let s = (f.0)(&g)
        && s.is_finite()
    {
        g.native_ppp = s.clamp(0.5, 4.0);
    }
    g
}

/// Runs `ui` until the app closes (`ViewportCommand::Close`) or a terminating signal
/// arrives.
pub fn run_ui(
    opts: RunOptions,
    renderer: impl Renderer,
    ui: impl FnMut(&mut egui::Ui),
) -> io::Result<()> {
    run_app(opts, renderer, ui)
}

/// Runs `app` until it closes (`ViewportCommand::Close`) or a terminating signal arrives.
pub fn run_app(opts: RunOptions, mut renderer: impl Renderer, mut app: impl App) -> io::Result<()> {
    // Signals come first, because a SIGTERM that arrives while the terminal is half set up
    // must still lead to a restore, not to the default action.
    let (tx, rx): (Sender<Wake>, Receiver<Wake>) = mpsc::channel();
    let signals = crate::signals::install(tx.clone())?;
    if crate::signals::quit_requested() {
        return Ok(());
    }
    let mut session = TtySession::enter(&opts.log)?;
    eprintln!(
        "[start] pid={} log={}",
        std::process::id(),
        opts.log.display()
    );

    // 1. Probe (synchronous, before the reader thread exists).
    let mut parser = Parser::new();
    let mut tty = session.reader()?;
    let (mut caps, leftovers) = probe(
        &mut tty,
        &mut parser,
        &renderer.probe_queries(),
        &renderer.probe_gfx_ids(),
        Duration::from_millis(500),
        &crate::signals::quit_requested,
    )?;
    eprintln!(
        "[probe] {:.1}ms timed_out={} xtversion={:?} kbd={:?} decrpm={:?} text_area_px={:?} cell_px={:?} osc22={} gfx={:?}",
        caps.elapsed.as_secs_f64() * 1e3,
        caps.timed_out,
        caps.xtversion,
        caps.kitty_kbd,
        caps.decrpm,
        caps.text_area_px,
        caps.cell_px,
        caps.osc22,
        caps.gfx
    );
    if crate::signals::quit_requested() {
        eprintln!("[quit] signal during startup");
        renderer.shutdown();
        drop(session);
        signals.close();
        return Ok(());
    }
    if let Err(e) = renderer.probe_result(&caps) {
        eprintln!("[probe] error: {e}");
        drop(session);
        signals.close();
        eprintln!("etui: {e}");
        std::process::exit(1);
    }
    let mut platform = Platform::new(caps.osc22, opts.log_events);
    session.set_teardown(teardown_bytes(&renderer, &platform));

    // 2. Geometry and modes.
    let mut geom = geometry(session.winsize()?, &caps, &opts);
    let modes = ModeSet {
        kitty_kbd: caps.kitty_kbd.is_some() && !opts.legacy_kbd,
        mouse_px: caps.mode_ok(1016),
        inband_resize: caps.mode_ok(2048),
    };
    session.enable_modes(modes)?;
    parser.set_kitty_kbd(modes.kitty_kbd);
    eprintln!("[geometry] {geom:?} modes={modes:?}");

    // 3. Threads.
    let mut reader = Reader::spawn(tty, parser, tx.clone())?;
    if !leftovers.is_empty() {
        let _ = tx.send(Wake::Input(leftovers));
    }
    let writer = Writer::spawn(session.writer()?, tx.clone());

    // 4. egui.
    let ctx = egui::Context::default();
    {
        let tx = tx.clone();
        ctx.set_request_repaint_callback(move |info| {
            let _ = tx.send(Wake::Repaint {
                pass_nr: info.current_cumulative_pass_nr,
                delay: info.delay,
            });
        });
    }
    app.setup(&ctx);
    app.geometry(&geom);
    renderer.configure(&geom);
    let px_base = if caps.is_kitty() { 0 } else { 1 };
    let mut translator = Translator::new(px_base, modes.mouse_px, modes.kitty_kbd);
    translator.set_geometry(&geom);

    let t0 = Instant::now();
    let min_frame = Duration::from_secs_f32(1.0 / opts.max_fps);
    // The shortest time between passes: max_fps, or the app's own interval if longer.
    let mut min_gap = min_frame;
    let mut clip_seq = 0;
    let mut next_pass: Option<Instant> = Some(t0);
    let mut last_pass: Option<Instant> = None;
    let mut events: Vec<egui::Event> = Vec::new();
    let mut ctrl: Vec<u8> = Vec::new();
    let mut focused = true;
    let mut quit = false;
    let mut pass_count: u64 = 0;
    let mut pending: Option<String> = None; // pass stats awaiting the encode half

    while !quit {
        // 5. Wait for something to do. While the renderer is not ready (the terminal is
        // behind) no pass is scheduled, and the terminal's reply or `wake_at` wakes us.
        let ready = renderer.ready_for_pass();
        let pass_at = next_pass.filter(|_| ready).map(|t| match last_pass {
            Some(l) => t.max(l + min_gap),
            None => t,
        });
        // A renderer follow-up only matters when it can be written, and WriterIdle wakes us
        // for that.
        let renderer_at = writer.is_idle().then(|| renderer.wake_at()).flatten();
        let deadline = match (pass_at, renderer_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let mut wakes = Vec::new();
        let first = match deadline {
            None => rx.recv().ok(),
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(w) => Some(w),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Wake::Quit),
            },
        };
        wakes.extend(first);
        wakes.extend(rx.try_iter());

        let mut resize: Option<Winsize> = None;
        for wake in wakes {
            match wake {
                Wake::Input(evs) => {
                    let ppp = geom.native_ppp * ctx.zoom_factor();
                    for ev in evs {
                        match &ev {
                            TermEvent::Reply(r) => {
                                caps.absorb(r);
                                renderer.on_reply(r);
                            }
                            TermEvent::Resize {
                                rows,
                                cols,
                                ypx,
                                xpx,
                            } => {
                                let report = winsize_from_report(*rows, *cols, *ypx, *xpx);
                                resize = Some(pick_winsize(session.winsize().ok(), report));
                            }
                            other => {
                                if let TermEvent::Focus(f) = other {
                                    focused = *f;
                                }
                                if opts.log_events {
                                    eprintln!("[input] {other:?}");
                                }
                                translator.translate(other, ppp, &mut events);
                                next_pass = Some(Instant::now());
                            }
                        }
                    }
                }
                Wake::Repaint { pass_nr, delay } => {
                    if pass_nr >= ctx.cumulative_pass_nr() {
                        let t = Instant::now().checked_add(delay);
                        next_pass = match (next_pass, t) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                    }
                }
                Wake::Resize => match session.winsize() {
                    Ok(ws) => resize = Some(ws),
                    Err(e) => eprintln!("[resize] winsize failed: {e}"),
                },
                Wake::Quit => {
                    eprintln!("[quit] signal or input closed");
                    quit = true;
                }
                Wake::WriterIdle => {}
            }
        }
        if let Some(ws) = resize {
            let g = geometry(ws, &caps, &opts);
            if g != geom && g.canvas_w > 0 && g.canvas_h > 0 {
                eprintln!("[resize] reconfigure {geom:?} -> {g:?}");
                geom = g;
                app.geometry(&geom);
                renderer.configure(&geom);
                translator.set_geometry(&geom);
                next_pass = Some(Instant::now());
            }
        }

        // 6. Run a pass if due.
        let now = Instant::now();
        let due = next_pass.is_some_and(|t| t <= now)
            && last_pass.is_none_or(|l| now >= l + min_gap)
            && renderer.ready_for_pass();
        if due && !quit {
            last_pass = Some(now);
            pass_count += 1;
            Translator::coalesce_motion(&mut events);
            let mut pass_events = std::mem::take(&mut events);
            if let Some(i) = release_split(&pass_events) {
                events = pass_events.split_off(i);
            }
            let ppp = geom.native_ppp;
            let zoom = ctx.zoom_factor();
            let mut raw = RawInput {
                screen_rect: Some(Rect::from_min_size(
                    Pos2::ZERO,
                    vec2(geom.canvas_w as f32, geom.canvas_h as f32) / (ppp * zoom),
                )),
                time: Some(t0.elapsed().as_secs_f64()),
                max_texture_side: Some(8192),
                focused,
                events: pass_events,
                ..Default::default()
            };
            if let Some(vp) = raw.viewports.get_mut(&ViewportId::ROOT) {
                vp.native_pixels_per_point = Some(ppp);
                vp.focused = Some(focused);
            }
            let t_ui = Instant::now();
            let mut out = ctx.run_ui(raw, |ui| app.ui(ui));
            let ui_ms = t_ui.elapsed().as_secs_f64() * 1e3;
            platform.handle(&out.platform_output, &mut ctrl);
            if platform.copy_count() != clip_seq {
                clip_seq = platform.copy_count();
                translator.set_clipboard(platform.clipboard().map(str::to_owned));
            }
            min_gap = app.frame_interval().map_or(min_frame, |d| d.max(min_frame));
            let close = Platform::wants_close(&out.viewport_output);
            let rs = renderer.render(&ctx, &mut out, &geom);
            let delay = out
                .viewport_output
                .get(&ViewportId::ROOT)
                .map_or(Duration::MAX, |v| v.repaint_delay);
            next_pass = if !events.is_empty() {
                Some(Instant::now()) // deferred input from a split
            } else if delay == Duration::MAX {
                None
            } else {
                Instant::now().checked_add(delay)
            };
            if opts.stats {
                pending = Some(format!(
                    "pass={pass_count} ui={ui_ms:.2} tess={:.2} raster={:.2} hash={:.2} redrawn={} changed={} next={} under={:.2} copy={:.2} cmp={:.2} skip={}",
                    rs.tess_ms,
                    rs.raster_ms,
                    rs.hash_ms,
                    rs.redrawn,
                    rs.changed,
                    if delay == Duration::MAX {
                        "idle".to_string()
                    } else {
                        format!("{:.0}ms", delay.as_secs_f64() * 1e3)
                    },
                    rs.underlay_ms,
                    rs.copy_ms,
                    rs.cmp_ms,
                    u8::from(rs.skipped),
                ));
            }
            if close {
                eprintln!("[quit] viewport close requested");
                quit = true;
            }
        }

        // 7. Encode and submit when the writer is idle.
        if writer.is_idle() && (renderer.has_damage() || !ctrl.is_empty()) {
            let enc = submit_frame(&writer, &mut renderer, &mut ctrl);
            if opts.stats {
                eprintln!(
                    "[stats] t={:.3} {} | dirty={} payload={} pty_bytes={} enc_ms={:.2}",
                    t0.elapsed().as_secs_f64(),
                    pending.take().unwrap_or_else(|| "pass=-".into()),
                    enc.tiles,
                    enc.payload_bytes,
                    enc.pty_bytes,
                    enc.encode_ms
                );
            }
        } else if let Some(p) = pending.take() {
            eprintln!(
                "[stats] t={:.3} {p} | dirty=0 pty_bytes=0",
                t0.elapsed().as_secs_f64()
            );
        }
    }

    // 8. Shutdown. Pixels are about to be deleted, so only pending control bytes, such as
    // an OSC 52 copy, still go out. Every wait has a time limit, because the terminal may
    // have stopped reading (a stopped kitty, a stalled SSH link).
    if writer.wait_idle(Duration::from_millis(500)) && !ctrl.is_empty() {
        writer.submit(std::mem::take(&mut ctrl));
    }
    writer.finish(Duration::from_millis(500));
    renderer.shutdown();
    session.set_teardown(teardown_bytes(&renderer, &platform));
    reader.stop(); // from here only the restore fence reads the tty
    drop(session); // restore (fenced), then renderer cleanups, then fds back
    signals.close(); // terminating signals get their default action back
    if let Some(code) = crate::signals::forced_exit_code() {
        std::process::exit(code);
    }
    ctx.on_exit();
    Ok(())
}

/// A pointer release must not share a pass with pointer motion or with a press. egui
/// applies drag movement only while the button is down (motion before a release is lost),
/// a widget that is released this pass reads the pass's *latest* pointer position (motion
/// after a release makes a slider jump there), and a press released in the same pass is
/// never seen as held (a scrub bar that acts while the button is down ignores the click).
/// All of these happen when kitty delivers several reports in one read.
/// Returns where to cut the pass. The rest goes to the next pass.
fn release_split(events: &[egui::Event]) -> Option<usize> {
    let is_move = |e: &egui::Event| matches!(e, egui::Event::PointerMoved(_));
    let is_press = |e: &egui::Event| matches!(e, egui::Event::PointerButton { pressed: true, .. });
    for (i, e) in events.iter().enumerate() {
        if !matches!(e, egui::Event::PointerButton { pressed: false, .. }) {
            continue;
        }
        if events[..i].iter().any(|e| is_move(e) || is_press(e)) {
            return Some(i);
        }
        if events[i + 1..].iter().any(is_move) {
            return Some(i + 1);
        }
    }
    None
}

fn teardown_bytes(renderer: &impl Renderer, platform: &Platform) -> Vec<u8> {
    let mut t = renderer.teardown_bytes();
    t.extend_from_slice(&platform.reset_bytes());
    t
}

fn submit_frame(writer: &Writer, renderer: &mut impl Renderer, ctrl: &mut Vec<u8>) -> EncodeStats {
    let mut buf = Vec::with_capacity(64 * 1024);
    buf.extend_from_slice(SYNC_BEGIN);
    buf.append(ctrl);
    let mut enc = renderer.encode(&mut buf);
    buf.extend_from_slice(SYNC_END);
    renderer.trailer(&mut buf);
    enc.pty_bytes = buf.len();
    writer.submit(buf);
    enc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(cols: u16, rows: u16, x: u16, y: u16) -> Winsize {
        Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: x,
            ws_ypixel: y,
        }
    }

    #[test]
    fn geometry_from_winsize() {
        let g = Geometry::new(ws(128, 42, 1280, 798), &Caps::default(), None);
        assert_eq!(
            (g.cell_w, g.cell_h, g.canvas_w, g.canvas_h),
            (10, 19, 1280, 798)
        );
        assert!((g.native_ppp - 19.0 / 17.0).abs() < 1e-6);
        let g = Geometry::new(ws(100, 31, 1000, 589), &Caps::default(), Some(9.0));
        assert_eq!(
            (g.cols, g.rows, g.canvas_w, g.canvas_h),
            (100, 31, 1000, 589)
        );
        assert_eq!(g.native_ppp, 4.0);
    }

    #[test]
    fn bogus_sizes_are_clamped() {
        // ESC[48;10;10;4000;4000t: 400 px cells.
        let g = Geometry::new(ws(10, 10, 4000, 4000), &Caps::default(), None);
        assert_eq!((g.cell_w, g.cell_h), (MAX_CELL_PX, MAX_CELL_PX));
        assert_eq!((g.canvas_w, g.canvas_h), (1280, 1280));
        // Near-u16::MAX everything: the canvas stays within MAX_CANVAS_PX per side.
        let g = Geometry::new(ws(65535, 65535, 65535, 65535), &Caps::default(), None);
        assert!(
            g.canvas_w <= MAX_CANVAS_PX && g.canvas_h <= MAX_CANVAS_PX,
            "{g:?}"
        );
        let g = Geometry::new(ws(300, 10, 65535, 65535), &Caps::default(), None);
        assert!(
            g.canvas_w <= MAX_CANVAS_PX && g.canvas_h <= MAX_CANVAS_PX,
            "{g:?}"
        );
        assert_eq!(g.canvas_w % g.cell_w, 0);
    }

    #[test]
    fn inband_report_loses_to_kernel_winsize() {
        let kernel = ws(128, 42, 1280, 798);
        assert_eq!(pick_winsize(Some(kernel), ws(10, 10, 4000, 4000)), kernel);
        // Without kernel pixel sizes, the report is used (and clamped by Geometry).
        let report = ws(100, 31, 1000, 589);
        assert_eq!(pick_winsize(Some(ws(100, 31, 0, 0)), report), report);
        assert_eq!(pick_winsize(None, report), report);
    }

    #[test]
    fn release_after_motion_goes_to_next_pass() {
        use egui::{Event, Modifiers, PointerButton};
        let btn = |pressed| Event::PointerButton {
            pos: Pos2::new(1.0, 1.0),
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let moved = Event::PointerMoved(Pos2::new(1.0, 1.0));
        assert_eq!(release_split(&[moved.clone(), btn(false)]), Some(1));
        assert_eq!(
            release_split(&[moved.clone(), btn(true), btn(false), moved.clone()]),
            Some(2)
        );
        assert_eq!(release_split(&[btn(false)]), None);
        // Motion after a release waits too, for example a synthesised release followed by
        // the move.
        assert_eq!(release_split(&[btn(false), moved.clone()]), Some(1));
        // A press and its release never share a pass: a click is two passes.
        assert_eq!(release_split(&[btn(true), btn(false)]), Some(1));
        assert_eq!(
            release_split(&[btn(true), btn(false), moved.clone()]),
            Some(1)
        );
        // A double click read at once: its second press and release are split too.
        let rest = [btn(false), btn(true), btn(false)];
        assert_eq!(release_split(&rest), Some(2));
        assert_eq!(release_split(&rest[2..]), None);
        assert_eq!(release_split(&[moved, btn(true)]), None);
    }

    #[test]
    fn scale_fn_applies_unless_scale_set() {
        let w = ws(128, 42, 1280, 798);
        let mut opts = RunOptions::from_env();
        opts.scale = None;
        // A closure: the policy can carry the app's own settings.
        let divisor = 9.5;
        opts.scale_fn = Some(ScaleFn::new(move |g| g.cell_h as f32 / divisor));
        assert_eq!(geometry(w, &Caps::default(), &opts).native_ppp, 2.0);
        opts.scale = Some(1.5);
        assert_eq!(geometry(w, &Caps::default(), &opts).native_ppp, 1.5);
        // Clamped like an explicit scale.
        opts.scale = None;
        opts.scale_fn = Some(ScaleFn::new(|_| 100.0));
        assert_eq!(geometry(w, &Caps::default(), &opts).native_ppp, 4.0);
        // A policy that returns NaN is ignored, and so is a NaN scale.
        let default = 19.0 / 17.0;
        opts.scale_fn = Some(ScaleFn::new(|_| f32::NAN));
        assert!((geometry(w, &Caps::default(), &opts).native_ppp - default).abs() < 1e-6);
        opts.scale_fn = None;
        assert!((geometry(w, &Caps::default(), &opts).native_ppp - default).abs() < 1e-6);
        opts.scale = Some(f32::NAN);
        assert!((geometry(w, &Caps::default(), &opts).native_ppp - default).abs() < 1e-6);
    }

    #[test]
    fn geometry_falls_back_to_csi_replies() {
        let caps = Caps {
            text_area_px: Some((1280, 798)),
            ..Default::default()
        };
        let g = Geometry::new(ws(128, 42, 0, 0), &caps, None);
        assert_eq!((g.cell_w, g.cell_h), (10, 19));
        let g = Geometry::new(ws(80, 24, 0, 0), &Caps::default(), None);
        assert_eq!((g.cell_w, g.cell_h, g.canvas_w), (8, 16, 640));
    }
}

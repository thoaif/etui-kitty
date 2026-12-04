//! The tty session. It enters raw mode and the alternate screen, turns terminal modes on,
//! redirects fds 1 and 2 to the log, and restores all of it on drop, on a panic and on
//! signals.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, Once};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};
use rustix::termios::{
    OptionalActions, QueueSelector, Termios, Winsize, tcflush, tcgetattr, tcgetwinsize, tcsetattr,
};

use crate::input::{Parser, Reply, TermEvent};

/// The writer holds this for each piece it writes, and the restore holds it too, so
/// restore bytes never land inside a half-written piece.
pub static TTY_WRITE_LOCK: Mutex<()> = Mutex::new(());

static EMERGENCY: Gate<Emergency> = Gate::new();
/// How long a second restore caller waits for the first one to finish.
const RESTORE_WAIT: Duration = Duration::from_secs(3);
/// How long the restore may spend writing its bytes when the terminal is not reading.
const RESTORE_WRITE_TIMEOUT: Duration = Duration::from_millis(500);
type Cleanup = Box<dyn Fn(Caught) + Send>;
static CLEANUPS: Mutex<Vec<Cleanup>> = Mutex::new(Vec::new());
static PANIC_HOOK: Once = Once::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hands the restore payload to exactly one caller. The first `begin` takes it, and
/// concurrent callers block until that first caller calls `finish`, so that nobody exits
/// the process while the terminal is still half restored.
pub struct Gate<T> {
    state: Mutex<GateState<T>>,
    done: Condvar,
}

enum GateState<T> {
    Idle,
    Armed(T),
    Running,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Gate<T> {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(GateState::Idle),
            done: Condvar::new(),
        }
    }

    pub fn arm(&self, t: T) {
        *lock(&self.state) = GateState::Armed(t);
    }

    /// Edits the payload if it is still armed.
    pub fn with_armed(&self, f: impl FnOnce(&mut T)) {
        if let GateState::Armed(t) = &mut *lock(&self.state) {
            f(t);
        }
    }

    /// Checks without blocking, so that a panic hook can call it.
    pub fn is_armed(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|g| matches!(*g, GateState::Armed(_)))
    }

    /// When armed, returns the payload, and the caller must call `finish`. When another
    /// caller is running, waits up to `wait` for it to finish, then returns `None`. When
    /// idle, returns `None`.
    pub fn begin(&self, wait: Duration) -> Option<T> {
        let mut g = lock(&self.state);
        match std::mem::replace(&mut *g, GateState::Running) {
            GateState::Armed(t) => Some(t),
            GateState::Running => {
                let _ = self
                    .done
                    .wait_timeout_while(g, wait, |s| matches!(s, GateState::Running));
                None
            }
            GateState::Idle => {
                *g = GateState::Idle;
                None
            }
        }
    }

    pub fn finish(&self) {
        *lock(&self.state) = GateState::Idle;
        self.done.notify_all();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ModeSet {
    pub kitty_kbd: bool,
    pub mouse_px: bool,
    pub inband_resize: bool,
}

impl ModeSet {
    pub fn enable_bytes(&self) -> Vec<u8> {
        let mut b = Vec::new();
        if self.kitty_kbd {
            b.extend_from_slice(b"\x1b[>31u");
        }
        b.extend_from_slice(b"\x1b[?1002h\x1b[?1003h\x1b[?1006h");
        if self.mouse_px {
            b.extend_from_slice(b"\x1b[?1016h");
        }
        b.extend_from_slice(b"\x1b[?1004h\x1b[?2004h");
        if self.inband_resize {
            b.extend_from_slice(b"\x1b[?2048h");
        }
        b
    }
}

/// Everything needed to restore the terminal from any thread.
struct Emergency {
    tty: OwnedFd,
    /// A separate non-blocking open of /dev/tty, so that restore can give up instead of
    /// hanging when the terminal stops reading.
    tty_nb: Option<OwnedFd>,
    orig: Termios,
    saved_out: OwnedFd,
    saved_err: OwnedFd,
    modes: ModeSet,
    extra: Vec<u8>,
}

/// The writer sets this while a frame is only partly written. It writes the pieces under
/// `TTY_WRITE_LOCK` one at a time, so restore can land between two pieces.
pub static MID_FRAME: AtomicBool = AtomicBool::new(false);
/// Set once restore has begun. The writer must not write another piece after this.
static RESTORE_STARTED: AtomicBool = AtomicBool::new(false);
/// True while the reader thread is running, which means it will see the reply to the
/// restore fence.
pub static READER_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The DA1 queries sent this session, by the probe and the restore fence, and the DA1
/// replies seen by the probe, the reader or the restore. The restore fence counts as
/// answered once every DA1 we sent was answered, because the reply to an abandoned startup
/// probe's DA1 arrives before the reply to the fence.
static DA1_SENT: AtomicU64 = AtomicU64::new(0);
static DA1_SEEN: AtomicU64 = AtomicU64::new(0);
const FENCE_TIMEOUT: Duration = Duration::from_millis(300);
/// A DA1 query. The terminal answers it after processing everything sent before it.
const FENCE: &[u8] = b"\x1b[c";

/// The writer checks this under `TTY_WRITE_LOCK` before every piece.
pub fn restore_started() -> bool {
    RESTORE_STARTED.load(Ordering::SeqCst)
}

pub fn note_da1_sent() {
    DA1_SENT.fetch_add(1, Ordering::SeqCst);
}

/// The probe, the reader thread and the restore call this for every DA1 reply they parse.
pub fn note_da1_seen() {
    DA1_SEEN.fetch_add(1, Ordering::SeqCst);
}

fn fence_answered() -> bool {
    DA1_SEEN.load(Ordering::SeqCst) >= DA1_SENT.load(Ordering::SeqCst)
}

/// Builds the full restore sequence and has no side effects. `extra` holds the teardown
/// bytes of the renderer and the platform output, such as `a=d,d=A`. With `mid_frame`,
/// the sequence first closes a half-written APC and the open synchronized update.
pub fn restore_bytes(modes: &ModeSet, extra: &[u8], mid_frame: bool) -> Vec<u8> {
    let mut b = Vec::new();
    if mid_frame {
        b.extend_from_slice(b"\x1b\\\x1b[?2026l");
    }
    b.extend_from_slice(extra);
    b.extend_from_slice(
        b"\x1b[?2048l\x1b[?2004l\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l",
    );
    if modes.kitty_kbd {
        b.extend_from_slice(b"\x1b[<u");
    }
    b.extend_from_slice(b"\x1b[0m\x1b[?25h\x1b[?1049l");
    b
}

/// How far the terminal got with what we sent, when the cleanups run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caught {
    /// It answered the restore fence, so it has processed every earlier byte.
    Up,
    /// The restore bytes were written but the fence went unanswered, as with a stopped
    /// terminal or a stalled link. The terminal may still read what we sent, later.
    Stalled,
    /// Writing failed (the terminal is gone) or there was no session.
    Gone,
}

/// Registers a callback that `emergency_restore` runs once the terminal has processed
/// everything we sent, or once the restore has given up waiting for it. The kitty renderer
/// uses one to unlink the shm objects the terminal never read.
pub fn on_emergency(f: impl Fn(Caught) + Send + 'static) {
    lock(&CLEANUPS).push(Box::new(f));
}

/// Restores the terminal if a session is active. The restore runs once. A caller that
/// arrives while another thread is restoring blocks until that restore is complete, and a
/// later call does nothing.
///
/// The restore bytes and a DA1 fence go out first. Once the reply to the fence is back,
/// the terminal has consumed every earlier image command, so no shm object is unlinked
/// before it was read and no late error reply is echoed onto the user's shell. Only then
/// does the restore put termios back, run the cleanups and return fds 1 and 2.
pub fn emergency_restore() {
    let Some(em) = EMERGENCY.begin(RESTORE_WAIT) else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(200);
    let guard = loop {
        match TTY_WRITE_LOCK.try_lock() {
            Ok(g) => break Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => break Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::sync::TryLockError::WouldBlock) => break None,
        }
    };
    // From here on the writer drops whatever is left of its frame.
    RESTORE_STARTED.store(true, Ordering::SeqCst);
    let mut bytes = restore_bytes(&em.modes, &em.extra, MID_FRAME.load(Ordering::SeqCst));
    bytes.extend_from_slice(FENCE);
    note_da1_sent();
    let out = em.tty_nb.as_ref().unwrap_or(&em.tty);
    let written = write_with_deadline(out, &bytes, Instant::now() + RESTORE_WRITE_TIMEOUT);
    let fenced = written.is_ok() && wait_fence(&em.tty);
    drop(guard);
    let _ = tcsetattr(&em.tty, OptionalActions::Now, &em.orig);
    if let Err(e) = &written {
        eprintln!("[restore] restore bytes not fully written: {e}");
    } else if !fenced {
        eprintln!("[restore] no fence reply within {FENCE_TIMEOUT:?}");
    }
    let caught = match (&written, fenced) {
        (Ok(()), true) => Caught::Up,
        // A terminal that is not reading (a full pty buffer) has stalled too, not vanished.
        (Ok(()), false) => Caught::Stalled,
        (Err(e), _) if e.kind() == io::ErrorKind::TimedOut => Caught::Stalled,
        (Err(_), _) => Caught::Gone,
    };
    for f in lock(&CLEANUPS).drain(..) {
        f(caught);
    }
    let _ = rustix::stdio::dup2_stdout(em.saved_out.as_fd());
    let _ = rustix::stdio::dup2_stderr(em.saved_err.as_fd());
    EMERGENCY.finish();
}

fn timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos().into(),
    }
}

/// Writes `bytes`, waiting for POLLOUT on EAGAIN, but never past `deadline`.
fn write_with_deadline(fd: &OwnedFd, mut bytes: &[u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(fd, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::AGAIN) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::ErrorKind::TimedOut.into());
                };
                let ts = timespec(left);
                let mut fds = [PollFd::new(fd, PollFlags::OUT)];
                match poll(&mut fds, Some(&ts)) {
                    Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                    Ok(_) | Err(rustix::io::Errno::INTR) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Waits until every DA1 we sent was answered, the fence being the last. The reader
/// thread sees the replies while it runs. Otherwise this reads the tty directly.
fn wait_fence(tty: &OwnedFd) -> bool {
    let deadline = Instant::now() + FENCE_TIMEOUT;
    // The reader may be stopped while we wait, when a normal shutdown races a second
    // signal. The reply is then still queued on the tty and we read it ourselves.
    while READER_ACTIVE.load(Ordering::SeqCst) {
        if fence_answered() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if fence_answered() {
        return true;
    }
    let mut parser = Parser::new();
    let mut buf = [0u8; 4096];
    let mut evs = Vec::new();
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let ts = timespec(left);
        let mut fds = [PollFd::new(tty, PollFlags::IN)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return false,
        }
        let Ok(n) = rustix::io::read(tty, &mut buf) else {
            return false;
        };
        parser.feed(&buf[..n], &mut evs);
        for e in evs.drain(..) {
            if matches!(e, TermEvent::Reply(Reply::Da1(_))) {
                note_da1_seen();
            }
        }
        if fence_answered() {
            return true;
        }
    }
    false
}

pub fn write_all_fd(fd: impl AsFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match rustix::io::write(&fd, bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub struct TtySession {
    tty: File,
}

impl TtySession {
    /// Opens /dev/tty, enters raw mode and the alternate screen, hides the cursor, and
    /// redirects fds 1 and 2 to `log`. From here on `eprintln!` is the logger.
    pub fn enter(log: &Path) -> io::Result<Self> {
        let tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
        let log_file = File::create(log)?;
        let orig = tcgetattr(&tty)?;
        let saved_out = rustix::io::dup(rustix::stdio::stdout())?;
        let saved_err = rustix::io::dup(rustix::stdio::stderr())?;
        let tty_nb = rustix::fs::open(
            "/dev/tty",
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok();
        RESTORE_STARTED.store(false, Ordering::SeqCst);
        MID_FRAME.store(false, Ordering::SeqCst);
        DA1_SENT.store(0, Ordering::SeqCst);
        DA1_SEEN.store(0, Ordering::SeqCst);
        EMERGENCY.arm(Emergency {
            tty: tty.as_fd().try_clone_to_owned()?,
            tty_nb,
            orig: orig.clone(),
            saved_out,
            saved_err,
            modes: ModeSet::default(),
            extra: Vec::new(),
        });
        let session = Self { tty };
        let mut raw = orig;
        raw.make_raw();
        tcsetattr(&session.tty, OptionalActions::Now, &raw)?;
        // Drop stale input, such as late probe replies addressed to a killed earlier
        // instance.
        let _ = tcflush(&session.tty, QueueSelector::IFlush);
        write_all_fd(&session.tty, b"\x1b[?1049h\x1b[?25l")?;
        rustix::stdio::dup2_stdout(log_file.as_fd())?;
        rustix::stdio::dup2_stderr(log_file.as_fd())?;
        PANIC_HOOK.call_once(|| {
            let prev = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                if EMERGENCY.is_armed() {
                    eprintln!("[panic] {info}"); // into the log, before fds are restored
                }
                emergency_restore();
                prev(info);
                // A panic off the main thread would leave the loop running on a restored tty.
                if std::thread::current().name() != Some("main") {
                    std::process::exit(101);
                }
            }));
        });
        Ok(session)
    }

    pub fn enable_modes(&mut self, modes: ModeSet) -> io::Result<()> {
        EMERGENCY.with_armed(|em| em.modes = modes);
        let _g = lock(&TTY_WRITE_LOCK);
        write_all_fd(&self.tty, &modes.enable_bytes())
    }

    pub fn set_teardown(&mut self, extra: Vec<u8>) {
        EMERGENCY.with_armed(|em| em.extra = extra);
    }

    pub fn reader(&self) -> io::Result<File> {
        self.tty.try_clone()
    }

    pub fn writer(&self) -> io::Result<File> {
        self.tty.try_clone()
    }

    pub fn winsize(&self) -> io::Result<Winsize> {
        Ok(tcgetwinsize(&self.tty)?)
    }

    pub fn restore(&mut self) {
        emergency_restore();
    }
}

impl Drop for TtySession {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_sequence() {
        let modes = ModeSet {
            kitty_kbd: true,
            mouse_px: true,
            inband_resize: true,
        };
        let b = restore_bytes(&modes, b"\x1b_Ga=d,d=A,q=2\x1b\\\x1b]22;\x1b\\", true);
        assert_eq!(
            b,
            b"\x1b\\\x1b[?2026l\x1b_Ga=d,d=A,q=2\x1b\\\x1b]22;\x1b\\\x1b[?2048l\x1b[?2004l\x1b[?1004l\x1b[?1016l\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[<u\x1b[0m\x1b[?25h\x1b[?1049l"
        );
        let b = restore_bytes(&ModeSet::default(), b"", false);
        assert!(!b.windows(4).any(|w| w == b"\x1b[<u"));
        assert!(
            b.starts_with(b"\x1b[?2048l"),
            "no APC/sync close unless mid-frame"
        );
        assert!(b.ends_with(b"\x1b[0m\x1b[?25h\x1b[?1049l"));
    }

    #[test]
    fn gate_is_once_and_wait() {
        use std::sync::Arc;
        let gate = Arc::new(Gate::new());
        assert!(
            gate.begin(Duration::ZERO).is_none(),
            "idle gate yields nothing"
        );
        gate.arm(7);
        assert!(gate.is_armed());
        let first = gate.begin(Duration::ZERO);
        assert_eq!(first, Some(7));
        // A second caller arriving while the first is running must block until finish().
        let g2 = gate.clone();
        let t0 = Instant::now();
        let second = std::thread::spawn(move || (g2.begin(Duration::from_secs(5)), t0.elapsed()));
        std::thread::sleep(Duration::from_millis(150));
        gate.finish();
        let (got, waited) = second.join().unwrap();
        assert_eq!(got, None);
        assert!(
            waited >= Duration::from_millis(140),
            "returned after {waited:?}"
        );
        assert!(
            gate.begin(Duration::ZERO).is_none(),
            "payload is handed out once"
        );
    }

    #[test]
    fn enable_sequence() {
        let all = ModeSet {
            kitty_kbd: true,
            mouse_px: true,
            inband_resize: true,
        };
        assert_eq!(
            all.enable_bytes(),
            b"\x1b[>31u\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1016h\x1b[?1004h\x1b[?2004h\x1b[?2048h"
        );
        assert_eq!(
            ModeSet::default().enable_bytes(),
            b"\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h"
        );
    }
}

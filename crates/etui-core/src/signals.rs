//! Signal handling. SIGWINCH becomes a resize, and SIGTERM, SIGINT and SIGHUP become a
//! quit. A second terminating signal runs the restore, or waits for one that is already
//! running, and exits with 128+n.
//!
//! The driver installs the handlers before it touches the terminal and closes them after
//! the terminal is restored. Outside a session the terminating signals get their default
//! action again. signal-hook cannot uninstall its OS-level handler, so this module
//! registers an action that emulates the default while no session is active.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGWINCH};
use signal_hook::iterator::{Handle, Signals};

use crate::driver::Wake;
use crate::tty::emergency_restore;

const TERMINATING: [i32; 3] = [SIGTERM, SIGINT, SIGHUP];

static QUIT: AtomicBool = AtomicBool::new(false);
static FORCED_EXIT: AtomicI32 = AtomicI32::new(0);
/// True while no session is active. Terminating signals then run their default action.
static OUTSIDE: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

/// A terminating signal arrived during the current session.
pub fn quit_requested() -> bool {
    QUIT.load(Ordering::SeqCst)
}

/// The exit code 128+n, if a second terminating signal has forced an exit.
pub fn forced_exit_code() -> Option<i32> {
    match FORCED_EXIT.load(Ordering::SeqCst) {
        0 => None,
        c => Some(c),
    }
}

fn outside_flag() -> io::Result<Arc<AtomicBool>> {
    let mut g = OUTSIDE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = &*g {
        return Ok(f.clone());
    }
    let flag = Arc::new(AtomicBool::new(true));
    for sig in TERMINATING {
        signal_hook::flag::register_conditional_default(sig, flag.clone())?;
    }
    *g = Some(flag.clone());
    Ok(flag)
}

pub struct SignalGuard {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
    outside: Arc<AtomicBool>,
}

pub fn install(tx: Sender<Wake>) -> io::Result<SignalGuard> {
    let outside = outside_flag()?;
    QUIT.store(false, Ordering::SeqCst);
    FORCED_EXIT.store(0, Ordering::SeqCst);
    let mut signals = Signals::new([SIGWINCH, SIGTERM, SIGINT, SIGHUP])?;
    outside.store(false, Ordering::SeqCst);
    let handle = signals.handle();
    let thread = std::thread::Builder::new()
        .name("etui-signals".into())
        .spawn(move || {
            for sig in signals.forever() {
                if sig == SIGWINCH {
                    let _ = tx.send(Wake::Resize);
                    continue;
                }
                eprintln!("[signal] {sig}");
                if QUIT.swap(true, Ordering::SeqCst) {
                    FORCED_EXIT.store(128 + sig, Ordering::SeqCst);
                    emergency_restore(); // waits if another thread is already restoring
                    std::process::exit(128 + sig);
                }
                let _ = tx.send(Wake::Quit);
            }
        })?;
    Ok(SignalGuard {
        handle,
        thread: Some(thread),
        outside,
    })
}

impl SignalGuard {
    /// Stops the signal thread and hands terminating signals back to their default action.
    pub fn close(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let Some(t) = self.thread.take() else { return };
        self.handle.close();
        let _ = t.join();
        self.outside.store(true, Ordering::SeqCst);
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

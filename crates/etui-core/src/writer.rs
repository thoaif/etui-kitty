//! The writer thread. It writes one frame buffer at a time, in 64 KB pieces, and takes
//! `TTY_WRITE_LOCK` for each piece. The driver submits a frame only when the writer is
//! idle. While a frame is being written, damage keeps accumulating in the renderer, so
//! the next frame carries the newest state.

use std::fs::File;
use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::driver::Wake;
use crate::tty::{MID_FRAME, TTY_WRITE_LOCK, restore_started};

const PIECE: usize = 64 * 1024;

#[derive(Default)]
struct Slot {
    buf: Option<Vec<u8>>,
    busy: bool,
    quit: bool,
}

pub struct Writer {
    shared: Arc<(Mutex<Slot>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Writer {
    pub fn spawn(mut tty: File, tx: Sender<Wake>) -> Self {
        let shared = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let sh = shared.clone();
        let handle = std::thread::Builder::new()
            .name("etui-writer".into())
            .spawn(move || {
                let (m, cv) = &*sh;
                loop {
                    let buf = {
                        let mut slot = m.lock().unwrap();
                        loop {
                            if let Some(b) = slot.buf.take() {
                                break b;
                            }
                            if slot.quit {
                                return;
                            }
                            slot = cv.wait(slot).unwrap();
                        }
                    };
                    let t = Instant::now();
                    MID_FRAME.store(true, Ordering::SeqCst);
                    let mut complete = true;
                    for piece in buf.chunks(PIECE) {
                        let _g = TTY_WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                        // Once restore has begun (under this lock), nothing more may reach
                        // the tty: it would land on the user's shell after `?1049l`.
                        if restore_started() {
                            complete = false;
                            break;
                        }
                        if let Err(e) = tty.write_all(piece) {
                            eprintln!("[write] error: {e}");
                            complete = false;
                            break;
                        }
                    }
                    if complete {
                        MID_FRAME.store(false, Ordering::SeqCst);
                    }
                    eprintln!(
                        "[write] bytes={} ms={:.2}{}",
                        buf.len(),
                        t.elapsed().as_secs_f64() * 1e3,
                        if complete { "" } else { " (abandoned)" }
                    );
                    m.lock().unwrap().busy = false;
                    cv.notify_all();
                    let _ = tx.send(Wake::WriterIdle);
                }
            })
            .expect("spawn writer thread");
        Self {
            shared,
            handle: Some(handle),
        }
    }

    pub fn is_idle(&self) -> bool {
        !self.shared.0.lock().unwrap().busy
    }

    /// Hands `buf` to the writer thread. Call it only when the writer is idle.
    pub fn submit(&self, buf: Vec<u8>) {
        let (m, cv) = &*self.shared;
        let mut slot = m.lock().unwrap();
        debug_assert!(!slot.busy, "submit while busy");
        slot.buf = Some(buf);
        slot.busy = true;
        cv.notify_all();
    }

    /// Waits until the frame being written is done. Returns false on timeout.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.shared;
        let slot = m.lock().unwrap();
        let (slot, _) = cv.wait_timeout_while(slot, timeout, |s| s.busy).unwrap();
        !slot.busy
    }

    /// Lets the frame being written finish, for up to `timeout`, then stops the thread. A
    /// writer blocked in `write` because the terminal is not reading is left running, not
    /// joined. It cannot write anything once restore has started. Returns whether the
    /// thread was joined.
    pub fn finish(mut self, timeout: Duration) -> bool {
        let idle = self.wait_idle(timeout);
        {
            let (m, cv) = &*self.shared;
            m.lock().unwrap().quit = true;
            cv.notify_all();
        }
        match self.handle.take() {
            Some(h) if idle => {
                let _ = h.join();
                true
            }
            _ => {
                eprintln!("[write] writer still blocked after {timeout:?}; not joining");
                false
            }
        }
    }
}

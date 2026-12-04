//! The capability probe at startup: one batch of queries that ends with a DA1 fence.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Write};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::input::{Parser, Reply, TermEvent};

#[derive(Clone, Debug, Default)]
pub struct Caps {
    pub xtversion: Option<String>,
    pub da1: Option<Vec<u16>>,
    pub kitty_kbd: Option<u32>,
    pub decrpm: HashMap<u16, u8>,
    /// `(w, h)` from `CSI 14 t`.
    pub text_area_px: Option<(u32, u32)>,
    /// `(w, h)` from `CSI 16 t`.
    pub cell_px: Option<(u32, u32)>,
    pub osc22: bool,
    pub gfx: HashMap<u32, (bool, String)>,
    pub timed_out: bool,
    pub elapsed: Duration,
}

impl Caps {
    pub fn absorb(&mut self, r: &Reply) {
        match r {
            Reply::Gfx { id, ok, msg } => {
                self.gfx.insert(*id, (*ok, msg.clone()));
            }
            Reply::Decrpm { mode, value } => {
                self.decrpm.insert(*mode, *value);
            }
            Reply::KittyKbd(f) => self.kitty_kbd = Some(*f),
            Reply::TextAreaPx { h, w } => self.text_area_px = Some((*w, *h)),
            Reply::CellPx { h, w } => self.cell_px = Some((*w, *h)),
            Reply::Da1(v) => self.da1 = Some(v.clone()),
            Reply::XtVersion(s) => self.xtversion = Some(s.clone()),
            Reply::Osc22(_) => self.osc22 = true,
        }
    }

    /// DECRPM said the mode is set (1) or reset (2), so the terminal recognises it.
    pub fn mode_ok(&self, m: u16) -> bool {
        matches!(self.decrpm.get(&m), Some(1 | 2))
    }

    pub fn is_kitty(&self) -> bool {
        self.xtversion
            .as_deref()
            .is_some_and(|v| v.contains("kitty"))
    }
}

/// The probe batch. `extra` holds the renderer's queries and goes after XTVERSION. The
/// DA1 at the end is the fence.
pub fn probe_bytes(extra: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"\x1b[>q");
    b.extend_from_slice(extra);
    b.extend_from_slice(b"\x1b[?2026$p\x1b[?2048$p\x1b[?1016$p");
    b.extend_from_slice(b"\x1b[?u");
    b.extend_from_slice(b"\x1b[14t\x1b[16t");
    b.extend_from_slice(b"\x1b]22;?__current__\x1b\\");
    b.extend_from_slice(b"\x1b[c");
    b
}

/// Absorbs probe replies and decides which DA1 is our own fence. It accepts a DA1 only
/// when our own graphics query ids were answered, or when no graphics reply came at all
/// from a terminal that is not kitty. Anything else is a stale batch, for example replies
/// addressed to a killed earlier instance, and it discards everything absorbed so far.
#[derive(Debug, Default)]
pub struct ProbeState {
    pub caps: Caps,
    own_gfx: Vec<u32>,
    pub stale_batches: u32,
}

impl ProbeState {
    pub fn new(own_gfx: &[u32]) -> Self {
        Self {
            own_gfx: own_gfx.to_vec(),
            ..Default::default()
        }
    }

    /// Returns true once the fence has been seen.
    pub fn reply(&mut self, r: &Reply) -> bool {
        if let Reply::Da1(_) = r {
            let own_answered = self.own_gfx.iter().all(|id| self.caps.gfx.contains_key(id));
            let no_gfx_at_all = self.caps.gfx.is_empty() && !self.caps.is_kitty();
            if own_answered || no_gfx_at_all {
                self.caps.absorb(r);
                return true;
            }
            self.stale_batches += 1;
            self.caps = Caps::default();
            return false;
        }
        self.caps.absorb(r);
        false
    }
}

/// Sends the probe batch in one write and reads replies until our DA1 fence arrives,
/// `timeout` passes, or `abort()` says a quit was requested. It runs before the reader
/// thread exists, and returns the input that is not a reply so that the caller can replay
/// it. `own_gfx` holds the image ids of the graphics queries inside `extra`.
pub fn probe(
    tty: &mut File,
    parser: &mut Parser,
    extra: &[u8],
    own_gfx: &[u32],
    timeout: Duration,
    abort: &dyn Fn() -> bool,
) -> io::Result<(Caps, Vec<TermEvent>)> {
    let start = Instant::now();
    tty.write_all(&probe_bytes(extra))?;
    tty.flush()?;
    crate::tty::note_da1_sent();
    let mut st = ProbeState::new(own_gfx);
    let mut leftovers = Vec::new();
    let mut buf = [0u8; 4096];
    let mut evs = Vec::new();
    let mut fenced = false;
    while !fenced {
        if start.elapsed() >= timeout || abort() {
            st.caps.timed_out = true;
            break;
        }
        let slice = Timespec {
            tv_sec: 0,
            tv_nsec: 50_000_000,
        };
        let mut fds = [PollFd::new(&*tty, PollFlags::IN)];
        match poll(&mut fds, Some(&slice)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => {}
            Err(e) => return Err(e.into()),
        }
        let n = match rustix::io::read(&*tty, &mut buf) {
            Ok(n) => n,
            Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
            Err(e) => return Err(e.into()),
        };
        evs.clear();
        parser.feed(&buf[..n], &mut evs);
        for e in evs.drain(..) {
            match e {
                TermEvent::Reply(r) => {
                    if matches!(r, Reply::Da1(_)) {
                        crate::tty::note_da1_seen();
                    }
                    fenced |= st.reply(&r);
                }
                other => leftovers.push(other),
            }
        }
    }
    if st.stale_batches > 0 {
        eprintln!("[probe] ignored {} stale reply batch(es)", st.stale_batches);
    }
    let mut caps = st.caps;
    caps.elapsed = start.elapsed();
    Ok((caps, leftovers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(st: &mut ProbeState, bytes: &[u8]) -> bool {
        let mut p = Parser::new();
        let mut evs = Vec::new();
        p.feed(bytes, &mut evs);
        let mut done = false;
        for e in evs {
            if let TermEvent::Reply(r) = e {
                done |= st.reply(&r);
            }
        }
        done
    }

    const KITTY_BATCH_31_32: &[u8] = b"\x1bP>|kitty(0.47.4)\x1b\\\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[?2026;2$y\x1b[?0u\x1b[4;798;1280t\x1b[6;19;10t\x1b[?62;52;c";

    #[test]
    fn stale_batch_from_another_instance_is_skipped() {
        let mut st = ProbeState::new(&[1001, 1002]);
        // A killed instance's replies (ids 31/32) arrive first: not our fence.
        assert!(!feed(&mut st, KITTY_BATCH_31_32));
        assert_eq!(st.stale_batches, 1);
        assert!(st.caps.gfx.is_empty());
        let ours =
            b"\x1bP>|kitty(0.47.4)\x1b\\\x1b_Gi=1001;OK\x1b\\\x1b_Gi=1002;OK\x1b\\\x1b[?62;52;c";
        assert!(feed(&mut st, ours));
        assert!(st.caps.gfx[&1001].0 && st.caps.gfx[&1002].0);
    }

    #[test]
    fn stale_kitty_da1_without_gfx_is_skipped() {
        // For example, leftovers of etui-probe (no graphics queries) in front of our batch.
        let mut st = ProbeState::new(&[7, 8]);
        assert!(!feed(&mut st, b"\x1bP>|kitty(0.47.4)\x1b\\\x1b[?62;52;c"));
        assert!(feed(
            &mut st,
            b"\x1bP>|kitty(0.47.4)\x1b\\\x1b_Gi=7;OK\x1b\\\x1b_Gi=8;ENOENT:x\x1b\\\x1b[?62;52;c"
        ));
        assert!(!st.caps.gfx[&8].0);
    }

    #[test]
    fn non_graphics_terminal_fences_on_first_da1() {
        let mut st = ProbeState::new(&[7, 8]);
        assert!(feed(&mut st, b"\x1b[?2026;2$y\x1b[?64;4c"));
        assert!(st.caps.gfx.is_empty());
        // Without own ids (etui-probe), any DA1 is the fence.
        let mut st = ProbeState::new(&[]);
        assert!(feed(&mut st, KITTY_BATCH_31_32));
    }
}

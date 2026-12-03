//! Pixel transports: POSIX shm objects (`t=s`) or inline base64 (+ zlib, `o=z`).

use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::sync::{Arc, Mutex};

use rustix::fs::Mode;
use rustix::shm::OFlags;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Shm,
    Direct,
}

impl Transport {
    /// `ETUI_TRANSPORT=shm|direct`.
    pub fn from_env() -> Option<Self> {
        match std::env::var("ETUI_TRANSPORT").ok()?.as_str() {
            "shm" => Some(Self::Shm),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }
}

const RECENT_CAP: usize = 4096;

/// Writes each tile to a fresh `/etui-<pid>-<seq>` object. kitty unlinks objects it
/// reads; `recent` remembers names so leftovers can be unlinked on exit.
pub struct Shm {
    pid: u32,
    seq: u64,
    recent: Arc<Mutex<VecDeque<String>>>,
}

impl Default for Shm {
    fn default() -> Self {
        Self::new()
    }
}

impl Shm {
    pub fn new() -> Self {
        Self {
            pid: std::process::id(),
            seq: 0,
            recent: Arc::default(),
        }
    }

    /// Shared list of names for emergency cleanup.
    pub fn recent(&self) -> Arc<Mutex<VecDeque<String>>> {
        self.recent.clone()
    }

    pub fn put(&mut self, px: &[u8]) -> io::Result<String> {
        self.seq += 1;
        let name = format!("/etui-{}-{}", self.pid, self.seq);
        let fd = rustix::shm::open(
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )?;
        // write(2), not mmap: a full /dev/shm gives ENOSPC instead of SIGBUS.
        if let Err(e) = etui_core::tty::write_all_fd(&fd, px) {
            let _ = rustix::shm::unlink(name.as_str());
            return Err(e);
        }
        let mut recent = self.recent.lock().unwrap();
        recent.push_back(name.clone());
        if recent.len() > RECENT_CAP {
            recent.pop_front();
        }
        Ok(name)
    }

    pub fn written(&self) -> u64 {
        self.seq
    }

    pub fn cleanup(&self) -> usize {
        cleanup_names(&self.recent)
    }
}

/// Unlinks every remembered name; ENOENT (already consumed by the terminal) is expected.
/// Returns how many objects were actually removed.
pub fn cleanup_names(recent: &Mutex<VecDeque<String>>) -> usize {
    let mut recent = recent.lock().unwrap_or_else(|e| e.into_inner());
    recent
        .drain(..)
        .filter(|n| rustix::shm::unlink(n.as_str()).is_ok())
        .count()
}

/// How many remembered objects still exist (not yet read and unlinked by the terminal).
pub fn count_existing(recent: &Mutex<VecDeque<String>>) -> usize {
    let recent = recent.lock().unwrap_or_else(|e| e.into_inner());
    recent
        .iter()
        .filter(|n| rustix::shm::open(n.as_str(), OFlags::RDONLY, Mode::empty()).is_ok())
        .count()
}

pub fn zlib1(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(
        Vec::with_capacity(data.len() / 8),
        flate2::Compression::new(1),
    );
    enc.write_all(data).expect("in-memory zlib");
    enc.finish().expect("in-memory zlib")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_put_round_trip() {
        let mut shm = Shm::new();
        let data: Vec<u8> = (0..130 * 133 * 4).map(|i| (i % 251) as u8).collect();
        let name = shm.put(&data).unwrap();
        assert!(name.starts_with(&format!("/etui-{}-", std::process::id())));
        let fd = rustix::shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).unwrap();
        let mut back = vec![0u8; data.len() + 16];
        let mut n = 0;
        loop {
            let r = rustix::io::read(&fd, &mut back[n..]).unwrap();
            if r == 0 {
                break;
            }
            n += r;
        }
        assert_eq!(&back[..n], &data[..]);
        // Cleanup unlinks it (as kitty would after reading).
        assert_eq!(shm.cleanup(), 1);
        assert!(rustix::shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).is_err());
        assert_eq!(shm.cleanup(), 0);
    }
}

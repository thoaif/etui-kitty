//! The two pixel transports: POSIX shm objects (`t=s`), and inline base64 (`t=d`) that is
//! compressed with zlib (`o=z`) when that makes it smaller.

use std::collections::VecDeque;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rustix::fs::Mode;
use rustix::shm::OFlags;

use crate::damage::TileGrid;
use crate::{encode, par};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Shm,
    Direct,
}

impl Transport {
    /// Reads `ETUI_TRANSPORT=shm|direct`.
    pub fn from_env() -> Option<Self> {
        match std::env::var("ETUI_TRANSPORT").ok()?.as_str() {
            "shm" => Some(Self::Shm),
            "direct" => Some(Self::Direct),
            _ => None,
        }
    }
}

const RECENT_CAP: usize = 4096;

/// The last sequence number in an object name. One counter for every `Shm` in the
/// process, so that two of them never pick the same name.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes each tile to a new `/etui-<pid>-<seq>` object. kitty unlinks the objects it
/// reads. `recent` keeps the names, so that the exit cleanup can unlink the objects left
/// over. A clone shares the list.
#[derive(Clone)]
pub struct Shm {
    pid: u32,
    /// `None` once the exit cleanup has closed it. No object is created after that.
    recent: Arc<Mutex<Option<VecDeque<String>>>>,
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
            recent: Arc::new(Mutex::new(Some(VecDeque::new()))),
        }
    }

    /// Writes `px` to a new object and returns its name. Safe to call from several
    /// threads at once. Fails without creating anything once the list is closed.
    pub fn put(&self, px: &[u8]) -> io::Result<String> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let name = format!("/etui-{}-{seq}", self.pid);
        let closed = || io::Error::other("closed for exit");
        // Record the name before the object exists, so that the exit cleanup also finds an
        // object that is still being written.
        {
            let mut recent = lock(&self.recent);
            let recent = recent.as_mut().ok_or_else(closed)?;
            recent.push_back(name.clone());
            if recent.len() > RECENT_CAP {
                recent.pop_front();
            }
        }
        let fd = rustix::shm::open(
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR,
            Mode::RUSR | Mode::WUSR,
        )?;
        // The exit cleanup may have run between the two steps, before this object existed.
        if lock(&self.recent).is_none() {
            let _ = rustix::shm::unlink(name.as_str());
            return Err(closed());
        }
        // Use write(2), not mmap, so that a full /dev/shm gives ENOSPC instead of SIGBUS.
        if let Err(e) = etui_core::tty::write_all_fd(&fd, px) {
            let _ = rustix::shm::unlink(name.as_str());
            return Err(e);
        }
        Ok(name)
    }

    /// How many names every `Shm` in this process has handed out.
    pub fn written(&self) -> u64 {
        SEQ.load(Ordering::Relaxed)
    }

    /// Unlinks every object written so far. The list stays open.
    pub fn cleanup(&self) -> usize {
        let names = lock(&self.recent).as_mut().map(std::mem::take);
        unlink_names(&names.unwrap_or_default())
    }

    /// For the exit cleanup: closes the list, so that no object is created from now on,
    /// and returns the names of the objects created so far.
    pub fn close(&self) -> VecDeque<String> {
        lock(&self.recent).take().unwrap_or_default()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Unlinks `names` and returns how many objects it removed. ENOENT is expected for an
/// object the terminal has already read.
pub fn unlink_names(names: &VecDeque<String>) -> usize {
    names
        .iter()
        .filter(|n| rustix::shm::unlink(n.as_str()).is_ok())
        .count()
}

/// Appends the tiles `which` of `grid`, whose pixels are in `fb`, to `out` as kitty
/// images and in that order: each through an object of `shm` when it is given, else
/// inline. The tiles are split over `threads` threads when there are enough of them.
///
/// Returns the pixel payload in bytes, and whether writing a shm object failed. A tile
/// whose object failed is sent inline, and so is every tile started after that.
pub fn write_tiles(
    out: &mut Vec<u8>,
    grid: &TileGrid,
    fb: &[u8],
    which: &[usize],
    shm: Option<&Shm>,
    threads: usize,
) -> (usize, bool) {
    let use_shm = AtomicBool::new(shm.is_some());
    let parts = par::chunks(which, threads, |part| {
        let (mut bytes, mut px, mut payload) = (Vec::new(), Vec::new(), 0);
        for &i in part {
            grid.copy_tile(i, fb, &mut px);
            let t = &grid.tiles[i];
            encode::cup(&mut bytes, t.cell_row, t.cell_col);
            if let Some(shm) = shm.filter(|_| use_shm.load(Ordering::Relaxed)) {
                match shm.put(&px) {
                    Ok(name) => {
                        encode::tile_shm(&mut bytes, t.id, t.w, t.h, &name);
                        payload += px.len();
                        continue;
                    }
                    Err(e) => {
                        if use_shm.swap(false, Ordering::Relaxed) {
                            eprintln!("[kitty] shm put failed ({e}); switching to direct");
                        }
                    }
                }
            }
            let z = zlib1(&px);
            if z.len() < px.len() {
                payload += z.len();
                encode::tile_direct(&mut bytes, t.id, t.w, t.h, &z, true);
            } else {
                payload += px.len();
                encode::tile_direct(&mut bytes, t.id, t.w, t.h, &px, false);
            }
        }
        (bytes, payload)
    });
    let mut payload = 0;
    for (bytes, n) in parts {
        out.extend_from_slice(&bytes);
        payload += n;
    }
    (payload, shm.is_some() && !use_shm.into_inner())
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
pub(crate) mod tests {
    use super::*;
    use base64::Engine as _;
    use base64::prelude::BASE64_STANDARD;
    use etui_core::Geometry;
    use std::io::Read as _;
    use std::time::{Duration, Instant};

    /// Held by every test that creates shm objects, so that a test knows which names come
    /// next and which of this process's objects are its own.
    pub(crate) struct ShmLock {
        _guard: std::sync::MutexGuard<'static, ()>,
    }

    pub(crate) fn shm_lock() -> ShmLock {
        static LOCK: Mutex<()> = Mutex::new(());
        ShmLock {
            _guard: LOCK.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// Unlinks what a failed test left, so that no object stays in /dev/shm for the next
    /// test.
    impl Drop for ShmLock {
        fn drop(&mut self) {
            for name in objects_left() {
                let _ = rustix::shm::unlink(format!("/{name}").as_str());
            }
        }
    }

    /// The shm objects of this process that exist.
    pub(crate) fn objects_left() -> Vec<String> {
        let ours = format!("etui-{}-", std::process::id());
        std::fs::read_dir("/dev/shm")
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(&ours))
            .collect()
    }

    fn read_object(name: &str) -> Vec<u8> {
        let fd = rustix::shm::open(name, OFlags::RDONLY, Mode::empty()).unwrap();
        let mut px = Vec::new();
        std::fs::File::from(fd).read_to_end(&mut px).unwrap();
        px
    }

    #[test]
    fn shm_put_round_trip() {
        let _lock = shm_lock();
        let shm = Shm::new();
        let data: Vec<u8> = (0..130 * 133 * 4).map(|i| (i % 251) as u8).collect();
        let name = shm.put(&data).unwrap();
        assert!(name.starts_with(&format!("/etui-{}-", std::process::id())));
        assert_eq!(read_object(&name), data);
        // A second `Shm` in the process picks another name.
        let other = Shm::new();
        assert_ne!(other.put(&data).unwrap(), name);
        assert_eq!(other.cleanup(), 1);
        // Cleanup unlinks it (as kitty would after reading).
        assert_eq!(shm.cleanup(), 1);
        assert!(rustix::shm::open(name.as_str(), OFlags::RDONLY, Mode::empty()).is_err());
        assert_eq!(shm.cleanup(), 0);
    }

    #[test]
    fn nothing_is_left_or_created_after_the_exit_cleanup() {
        let _lock = shm_lock();
        let shm = Shm::new();
        let px = vec![7u8; 128 * 136 * 4];
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..200 {
                        if shm.put(&px).is_err() {
                            break;
                        }
                    }
                });
            }
            // Once the first object exists, run the exit cleanup, as a second signal
            // would while a frame is being encoded.
            let give_up = Instant::now() + Duration::from_secs(5);
            while lock(&shm.recent).as_ref().is_some_and(VecDeque::is_empty)
                && Instant::now() < give_up
            {}
            unlink_names(&shm.close());
        });
        assert_eq!(objects_left(), Vec::<String>::new());
        assert!(shm.put(&px).is_err());
        assert_eq!(objects_left(), Vec::<String>::new());
    }

    /// 60 tiles, more than `par::MIN_PARALLEL`: gradients that zlib shrinks, and noise
    /// that it does not.
    fn canvas() -> (TileGrid, Vec<u8>) {
        let g = Geometry::from_cells(128, 42, 10, 19, 1.0);
        let (w, h) = (g.canvas_w as usize, g.canvas_h as usize);
        let mut seed = 1u32;
        let mut fb = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                if (x / 130 + y / 133) % 3 == 0 {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    fb.extend_from_slice(&seed.to_le_bytes());
                } else {
                    let v = (x + 2 * y) as u8;
                    fb.extend_from_slice(&[v, v / 2, 255 - v, 255]);
                }
            }
        }
        (TileGrid::new(&g, 128), fb)
    }

    /// Returns `out` with each shm object's name replaced by what the object holds, and
    /// unlinks the objects.
    fn read_names(out: &[u8]) -> Vec<u8> {
        let mut read = Vec::new();
        for cmd in std::str::from_utf8(out).unwrap().split_inclusive("\x1b\\") {
            match cmd.rsplit_once(';') {
                Some((ctrl, b64)) if ctrl.contains(",t=s,") => {
                    let name = BASE64_STANDARD.decode(b64.trim_end_matches("\x1b\\"));
                    let name = String::from_utf8(name.unwrap()).unwrap();
                    read.extend_from_slice(ctrl.as_bytes());
                    read.extend(read_object(&name));
                    rustix::shm::unlink(name.as_str()).unwrap();
                }
                _ => read.extend_from_slice(cmd.as_bytes()),
            }
        }
        read
    }

    #[test]
    fn threads_write_the_same_bytes_as_one() {
        let _lock = shm_lock();
        let (grid, fb) = canvas();
        // Not every tile, so that a chunk is not a plain range of tile indices.
        let which: Vec<usize> = (0..grid.tiles.len()).filter(|i| i % 9 != 4).collect();
        assert!(which.len() >= par::MIN_PARALLEL);
        let shm = Shm::new();
        let write = |shm: Option<&Shm>, threads| {
            let mut out = Vec::new();
            let (payload, failed) = write_tiles(&mut out, &grid, &fb, &which, shm, threads);
            assert!(!failed);
            (out, payload)
        };
        let one = write(None, 1);
        let s = String::from_utf8_lossy(&one.0);
        assert!(
            s.contains(",o=z,") && s.contains("t=d,f=32,s="),
            "both kinds of tile"
        );
        assert!(write(None, 4) == one, "direct: 4 threads differ from 1");
        let (out, payload) = write(Some(&shm), 1);
        let one = (read_names(&out), payload);
        let (out, payload) = write(Some(&shm), 4);
        assert!(
            (read_names(&out), payload) == one,
            "shm: 4 threads differ from 1"
        );
        assert_eq!(objects_left(), Vec::<String>::new());
    }
}

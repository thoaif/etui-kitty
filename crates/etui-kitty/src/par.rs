//! Per-tile work split over a few threads: hashing the tiles and writing them out.

/// With fewer tiles than this, `chunks` runs everything on the calling thread. Measured
/// at 4K with 4 threads, hashing gains from threads from about 16 tiles on, and writing
/// tiles from about 4. Below that, starting the threads costs more than they save.
pub(crate) const MIN_PARALLEL: usize = 16;

/// Threads used when `ETUI_THREADS` is not set.
const DEFAULT_THREADS: usize = 4;

/// How many threads per-tile work may use, counting the calling thread: `ETUI_THREADS`, or
/// 4 when it is unset, 0 or not a number. Never more than the number of CPUs.
pub fn threads() -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::env::var("ETUI_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_THREADS)
        .min(cpus)
}

/// Cuts the tile indices `tiles` into at most `threads` contiguous chunks, runs `f` on all
/// of them at once and returns the results in the order of the chunks. The first chunk
/// runs on the calling thread. Fewer than `MIN_PARALLEL` tiles make a single chunk, so no
/// thread is started.
pub(crate) fn chunks<R: Send>(
    tiles: &[usize],
    threads: usize,
    f: impl Fn(&[usize]) -> R + Sync,
) -> Vec<R> {
    let n = if tiles.len() < MIN_PARALLEL {
        1
    } else {
        threads.max(1)
    };
    let mut parts = tiles.chunks(tiles.len().div_ceil(n).max(1));
    let first = parts.next().unwrap_or_default();
    std::thread::scope(|s| {
        let rest: Vec<_> = parts.map(|part| s.spawn(|| f(part))).collect();
        let mut out = vec![f(first)];
        for h in rest {
            out.push(h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_keep_order_and_stay_on_the_caller_below_the_threshold() {
        let caller = std::thread::current().id();
        for len in [0, 1, MIN_PARALLEL - 1, MIN_PARALLEL, 100] {
            for threads in [1, 3, 4, 8] {
                let items: Vec<usize> = (0..len).collect();
                let parts = chunks(&items, threads, |part| {
                    (part.to_vec(), std::thread::current().id())
                });
                let flat: Vec<usize> = parts.iter().flat_map(|(p, _)| p.clone()).collect();
                assert_eq!(flat, items, "len {len}, {threads} threads");
                let others = parts.iter().filter(|(_, id)| *id != caller).count();
                let expect = if len < MIN_PARALLEL { 0 } else { threads - 1 };
                assert_eq!(others, expect, "len {len}, {threads} threads");
                assert_eq!(parts[0].1, caller);
            }
        }
    }
}

//! Encoders for the kitty graphics protocol. They only append bytes to a buffer.
//! `docs/architecture.md` describes the byte formats.

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use std::io::Write as _;

pub use etui_core::driver::{SYNC_BEGIN, SYNC_END};

/// Deletes every image and placement, and asks kitty not to reply (`q=2`).
pub const DELETE_ALL: &[u8] = b"\x1b_Ga=d,d=A,q=2\x1b\\";

/// Base64 bytes per chunk for direct transmission (a multiple of 4).
pub const CHUNK: usize = 4096;

/// Moves the cursor to a 0-based cell.
pub fn cup(out: &mut Vec<u8>, row: u32, col: u32) {
    write!(out, "\x1b[{};{}H", row + 1, col + 1).unwrap();
}

/// Transmits and places a tile from a POSIX shm object of exactly `w·h·4` bytes.
pub fn tile_shm(out: &mut Vec<u8>, id: u32, w: usize, h: usize, name: &str) {
    write!(
        out,
        "\x1b_Ga=T,t=s,f=32,s={w},v={h},i={id},p=1,C=1,q=1;{}\x1b\\",
        BASE64_STANDARD.encode(name.as_bytes())
    )
    .unwrap();
}

/// Transmits and places a tile inline. `data` is raw RGBA, or zlib when `compressed` is
/// set.
pub fn tile_direct(out: &mut Vec<u8>, id: u32, w: usize, h: usize, data: &[u8], compressed: bool) {
    let b64 = BASE64_STANDARD.encode(data);
    let b64 = b64.as_bytes();
    let o = if compressed { ",o=z" } else { "" };
    let mut chunks = b64.chunks(CHUNK).peekable();
    let first = chunks.next().unwrap_or(b"");
    let more = chunks.peek().is_some();
    write!(
        out,
        "\x1b_Ga=T,t=d,f=32{o},s={w},v={h},i={id},p=1,C=1,q=1{};",
        if more { ",m=1" } else { "" }
    )
    .unwrap();
    out.extend_from_slice(first);
    out.extend_from_slice(b"\x1b\\");
    while let Some(c) = chunks.next() {
        let m = if chunks.peek().is_some() { 1 } else { 0 };
        write!(out, "\x1b_Gm={m};").unwrap();
        out.extend_from_slice(c);
        out.extend_from_slice(b"\x1b\\");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::zlib1;
    use std::io::Read as _;

    /// Splits `ESC _ G <ctrl> ; <payload> ESC \` commands.
    fn split_apcs(b: &[u8]) -> Vec<(String, Vec<u8>)> {
        let s = String::from_utf8(b.to_vec()).unwrap();
        s.split("\x1b\\")
            .filter(|p| !p.is_empty())
            .map(|p| {
                let body = p.strip_prefix("\x1b_G").expect("APC");
                let (ctrl, payload) = body.split_once(';').unwrap();
                (ctrl.to_string(), payload.as_bytes().to_vec())
            })
            .collect()
    }

    #[test]
    fn tile_shm_exact() {
        let mut out = Vec::new();
        cup(&mut out, 7, 13);
        tile_shm(&mut out, 12, 130, 133, "/etui-42-7");
        assert_eq!(
            out,
            b"\x1b[8;14H\x1b_Ga=T,t=s,f=32,s=130,v=133,i=12,p=1,C=1,q=1;L2V0dWktNDItNw==\x1b\\"
        );
    }

    #[test]
    fn tile_direct_round_trip() {
        // Noisy data so zlib output spans several chunks.
        let mut seed = 12345u32;
        let tile: Vec<u8> = (0..130 * 133 * 4)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (seed >> 16) as u8
            })
            .collect();
        let z = zlib1(&tile);
        let mut out = Vec::new();
        tile_direct(&mut out, 5, 130, 133, &z, true);
        let apcs = split_apcs(&out);
        assert!(apcs.len() > 2);
        assert_eq!(
            apcs[0].0,
            "a=T,t=d,f=32,o=z,s=130,v=133,i=5,p=1,C=1,q=1,m=1"
        );
        for (i, (ctrl, payload)) in apcs.iter().enumerate().skip(1) {
            let last = i == apcs.len() - 1;
            assert_eq!(ctrl, if last { "m=0" } else { "m=1" });
            if !last {
                assert_eq!(payload.len(), CHUNK);
            }
        }
        assert_eq!(apcs[0].1.len(), CHUNK);
        let b64: Vec<u8> = apcs.iter().flat_map(|(_, p)| p.clone()).collect();
        let dec = BASE64_STANDARD.decode(&b64).unwrap();
        let mut inflated = Vec::new();
        flate2::read::ZlibDecoder::new(&dec[..])
            .read_to_end(&mut inflated)
            .unwrap();
        assert_eq!(inflated, tile);
    }

    #[test]
    fn tile_direct_single_chunk_has_no_m() {
        let mut out = Vec::new();
        tile_direct(&mut out, 1, 1, 1, &[1, 2, 3, 255], false);
        assert_eq!(
            out,
            b"\x1b_Ga=T,t=d,f=32,s=1,v=1,i=1,p=1,C=1,q=1;AQID/w==\x1b\\"
        );
    }
}

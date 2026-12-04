//! A byte-level parser for terminal input. It never stalls, because it drops anything it
//! does not know.
//!
//! A test checks that feeding it byte by byte gives the same events as feeding it the
//! whole buffer at once, apart from where adjacent `Text` runs are split.

use super::keys;
use super::{
    KeyCode, KeyEvent, KeyKind, Mods, MouseButton, MouseEvent, MouseKind, Reply, TermEvent,
};

const MAX_SEQ: usize = 4096;
const MAX_STR: usize = 1 << 16;
const PASTE_END: &[u8] = b"\x1b[201~";
/// The parser drops a bracketed paste larger than this. It logs the drop and never types
/// the paste in as keys.
pub const MAX_PASTE: usize = 4 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StrKind {
    Osc,
    Dcs,
    Apc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    Ss3,
    Str(StrKind),
    /// ESC was seen inside a string, and `\` now terminates the string.
    StrEsc(StrKind),
    Paste,
    /// A paste grew past the cap, so its bytes are dropped up to `CSI 201~`.
    PasteDiscard,
}

#[derive(Debug)]
pub struct Parser {
    state: State,
    seq: Vec<u8>,
    utf8: Vec<u8>,
    text: String,
    /// The kitty keyboard protocol (with event types) is active, so releases will follow.
    kitty_kbd: bool,
    paste_cap: usize,
    /// The size in bytes of the paste being discarded, for the log line.
    discarded: usize,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            seq: Vec::new(),
            utf8: Vec::new(),
            text: String::new(),
            kitty_kbd: false,
            paste_cap: MAX_PASTE,
            discarded: 0,
        }
    }

    pub fn set_kitty_kbd(&mut self, on: bool) {
        self.kitty_kbd = on;
    }

    pub fn set_paste_cap(&mut self, bytes: usize) {
        self.paste_cap = bytes;
    }

    /// True inside a bracketed paste: `CSI 200~` was seen and `CSI 201~` was not yet.
    pub fn paste_pending(&self) -> bool {
        matches!(self.state, State::Paste | State::PasteDiscard)
    }

    /// Gives up on an unterminated bracketed paste and parses everything buffered since
    /// `CSI 200~` again as ordinary input, so that keys typed meanwhile become keys again.
    /// A paste already over the cap is dropped instead, and never replayed as keystrokes.
    pub fn abort_paste(&mut self, out: &mut Vec<TermEvent>) {
        if self.state == State::PasteDiscard {
            eprintln!(
                "[input] dropped a bracketed paste over {} bytes ({} bytes, unterminated)",
                self.paste_cap, self.discarded
            );
            self.seq.clear();
            self.state = State::Ground;
            return;
        }
        if self.state != State::Paste {
            return;
        }
        let bytes = std::mem::take(&mut self.seq);
        self.state = State::Ground;
        for b in bytes {
            self.byte(b, out);
        }
        self.flush_text(out);
    }

    /// True while a lone ESC is waiting. The caller should call `flush_timeout` after about
    /// 50 ms without input.
    pub fn esc_pending(&self) -> bool {
        self.state == State::Escape
    }

    pub fn flush_timeout(&mut self, out: &mut Vec<TermEvent>) {
        if self.state == State::Escape {
            self.state = State::Ground;
            out.push(TermEvent::Key(KeyEvent::legacy(
                KeyCode::Escape,
                Mods::NONE,
            )));
        }
    }

    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<TermEvent>) {
        for &b in bytes {
            self.byte(b, out);
        }
        self.flush_text(out);
    }

    fn flush_text(&mut self, out: &mut Vec<TermEvent>) {
        if !self.text.is_empty() {
            out.push(TermEvent::Text(std::mem::take(&mut self.text)));
        }
    }

    fn legacy_key(&mut self, key: KeyCode, mods: Mods, out: &mut Vec<TermEvent>) {
        self.flush_text(out);
        out.push(TermEvent::Key(KeyEvent::legacy(key, mods)));
    }

    fn byte(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        match self.state {
            State::Ground => self.ground(b, out),
            State::Escape => self.escape(b, out),
            State::Csi => match b {
                0x20..=0x3f => {
                    if self.seq.len() < MAX_SEQ {
                        self.seq.push(b);
                    }
                }
                0x40..=0x7e => {
                    self.state = State::Ground;
                    let seq = std::mem::take(&mut self.seq);
                    self.csi(&seq, b, out);
                }
                0x1b => self.state = State::Escape,
                0x00..=0x1f => {} // C0 inside CSI: ignored
                _ => self.state = State::Ground,
            },
            State::Ss3 => {
                self.state = State::Ground;
                if let Some(k) = keys::from_letter(b) {
                    self.legacy_key(k, Mods::NONE, out);
                }
            }
            State::Str(kind) => match b {
                0x1b => self.state = State::StrEsc(kind),
                0x07 => {
                    self.state = State::Ground;
                    let s = std::mem::take(&mut self.seq);
                    self.string(kind, &s, out);
                }
                _ => {
                    if self.seq.len() < MAX_STR {
                        self.seq.push(b);
                    }
                }
            },
            State::StrEsc(kind) => {
                let s = std::mem::take(&mut self.seq);
                if b == b'\\' {
                    self.state = State::Ground;
                    self.string(kind, &s, out);
                } else {
                    // Unterminated string: drop it and treat ESC as the start of a new sequence.
                    self.state = State::Escape;
                    self.escape(b, out);
                }
            }
            State::Paste => {
                self.seq.push(b);
                if self.seq.ends_with(PASTE_END) {
                    let n = self.seq.len() - PASTE_END.len();
                    let text = String::from_utf8_lossy(&self.seq[..n]).into_owned();
                    self.seq.clear();
                    self.state = State::Ground;
                    out.push(TermEvent::Paste(text));
                } else if self.seq.len() > self.paste_cap {
                    // Too big to be anything but a paste. Never type it in as keys,
                    // because an app's single-key shortcuts would fire. Drop it to its
                    // end and keep only enough bytes to spot `CSI 201~`.
                    self.discarded = self.seq.len();
                    let keep = self.seq.len() - (PASTE_END.len() - 1);
                    self.seq.drain(..keep);
                    self.state = State::PasteDiscard;
                }
            }
            State::PasteDiscard => {
                self.seq.push(b);
                self.discarded += 1;
                if self.seq.ends_with(PASTE_END) {
                    eprintln!(
                        "[input] dropped a bracketed paste over {} bytes ({} bytes)",
                        self.paste_cap,
                        self.discarded - PASTE_END.len()
                    );
                    self.seq.clear();
                    self.state = State::Ground;
                } else if self.seq.len() >= PASTE_END.len() {
                    self.seq.remove(0);
                }
            }
        }
    }

    fn ground(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        if !self.utf8.is_empty() || b >= 0x80 {
            self.utf8_byte(b, out);
            return;
        }
        match b {
            0x1b => {
                self.flush_text(out);
                self.state = State::Escape;
            }
            0x20..=0x7e => self.text.push(b as char),
            _ => {
                if let Some((k, m)) = control_key(b) {
                    self.legacy_key(k, m, out);
                }
            }
        }
    }

    fn utf8_byte(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        self.utf8.push(b);
        match std::str::from_utf8(&self.utf8) {
            Ok(s) => {
                self.text.push_str(s);
                self.utf8.clear();
            }
            Err(e) if e.error_len().is_some() || self.utf8.len() >= 4 => {
                // Invalid sequence: drop it and resynchronise.
                self.utf8.clear();
                if b < 0x80 {
                    self.ground(b, out);
                }
            }
            Err(_) => {} // incomplete, wait for more
        }
    }

    fn escape(&mut self, b: u8, out: &mut Vec<TermEvent>) {
        self.seq.clear();
        self.state = State::Ground;
        match b {
            b'[' => self.state = State::Csi,
            b'O' => self.state = State::Ss3,
            b']' => self.state = State::Str(StrKind::Osc),
            b'P' => self.state = State::Str(StrKind::Dcs),
            b'_' => self.state = State::Str(StrKind::Apc),
            b'\\' => {} // stray ST
            0x1b => {
                // ESC ESC: the first one was a plain Escape.
                self.legacy_key(KeyCode::Escape, Mods::NONE, out);
                self.state = State::Escape;
            }
            0x20..=0x7e => {
                let c = b as char;
                self.legacy_key(KeyCode::Char(c), Mods(Mods::ALT), out);
            }
            0x00..=0x1f | 0x7f => {
                if let Some((k, m)) = control_key(b) {
                    self.legacy_key(k, Mods(m.0 | Mods::ALT), out);
                }
            }
            _ => {
                self.legacy_key(KeyCode::Escape, Mods::NONE, out);
                self.ground(b, out);
            }
        }
    }

    fn csi(&mut self, seq: &[u8], fin: u8, out: &mut Vec<TermEvent>) {
        self.flush_text(out);
        let (prefix, rest) = match seq.first() {
            Some(&p @ (b'<' | b'=' | b'>' | b'?')) => (Some(p), &seq[1..]),
            _ => (None, seq),
        };
        let split = rest
            .iter()
            .position(|b| (0x20..=0x2f).contains(b))
            .unwrap_or(rest.len());
        let (params, inter) = rest.split_at(split);
        let p = Params::parse(params);
        let ev = match (prefix, inter, fin) {
            (Some(b'<'), b"", b'M' | b'm') => mouse(&p, fin == b'm'),
            (Some(b'?'), b"", b'u') => Some(TermEvent::Reply(Reply::KittyKbd(p.get(0, 0)))),
            (Some(b'?'), b"$", b'y') => Some(TermEvent::Reply(Reply::Decrpm {
                mode: p.get(0, 0) as u16,
                value: p.get(1, 0) as u8,
            })),
            (Some(b'?'), b"", b'c') => Some(TermEvent::Reply(Reply::Da1(
                // kitty ends the list with `;`, giving an empty last parameter.
                p.0.iter()
                    .filter_map(|v| v.first().copied().flatten().map(|n| n as u16))
                    .collect(),
            ))),
            (None, b"", b't') => match p.get(0, 0) {
                4 => Some(TermEvent::Reply(Reply::TextAreaPx {
                    h: p.get(1, 0),
                    w: p.get(2, 0),
                })),
                6 => Some(TermEvent::Reply(Reply::CellPx {
                    h: p.get(1, 0),
                    w: p.get(2, 0),
                })),
                48 => Some(TermEvent::Resize {
                    rows: p.get(1, 0) as u16,
                    cols: p.get(2, 0) as u16,
                    ypx: p.get(3, 0) as u16,
                    xpx: p.get(4, 0) as u16,
                }),
                _ => None,
            },
            (None, b"", b'u') => self.kitty_key(&p),
            (None, b"", b'~') => match p.get(0, 0) {
                200 => {
                    self.state = State::Paste;
                    self.seq.clear();
                    None
                }
                n => keys::from_tilde(n).map(|k| self.csi_key(k, &p)),
            },
            (None, b"", b'Z') => Some(TermEvent::Key(KeyEvent {
                legacy: !self.kitty_kbd,
                ..KeyEvent::press(KeyCode::Tab, Mods(Mods::SHIFT))
            })),
            (None, b"", b'I') if p.0.is_empty() => Some(TermEvent::Focus(true)),
            (None, b"", b'O') if p.0.is_empty() => Some(TermEvent::Focus(false)),
            // `CSI R` is a cursor position report, never F3 here.
            (None, b"", f) if f != b'R' => keys::from_letter(f).map(|k| self.csi_key(k, &p)),
            _ => None,
        };
        out.extend(ev);
    }

    /// `CSI [n] ; mods[:type] <final>` for named keys.
    fn csi_key(&self, key: KeyCode, p: &Params) -> TermEvent {
        let mods = Mods::from_param(p.get(1, 0).max(1));
        TermEvent::Key(KeyEvent {
            key,
            mods,
            kind: event_kind(p.get(1, 1)),
            text: None,
            base: None,
            legacy: !self.kitty_kbd,
        })
    }

    /// `CSI code[:shifted[:base]] ; mods[:type] ; text u`
    fn kitty_key(&self, p: &Params) -> Option<TermEvent> {
        let code = p.opt(0, 0)?;
        let mods = Mods::from_param(p.get(1, 0).max(1));
        let text: String =
            p.0.get(2)
                .map(|cps| {
                    cps.iter()
                        .filter_map(|c| c.and_then(char::from_u32))
                        .collect()
                })
                .unwrap_or_default();
        Some(TermEvent::Key(KeyEvent {
            key: keys::from_kitty_code(code),
            mods,
            kind: event_kind(p.get(1, 1)),
            text: (!text.is_empty()).then_some(text),
            base: p.opt(0, 2).and_then(char::from_u32),
            legacy: !self.kitty_kbd,
        }))
    }

    fn string(&mut self, kind: StrKind, s: &[u8], out: &mut Vec<TermEvent>) {
        self.flush_text(out);
        let ev = match kind {
            StrKind::Apc => s.strip_prefix(b"G").map(|body| {
                let (ctrl, msg) = match body.iter().position(|&b| b == b';') {
                    Some(i) => (&body[..i], &body[i + 1..]),
                    None => (body, &b""[..]),
                };
                let id = ctrl
                    .split(|&b| b == b',')
                    .find_map(|kv| kv.strip_prefix(b"i="))
                    .and_then(|v| std::str::from_utf8(v).ok()?.parse().ok())
                    .unwrap_or(0);
                let msg = String::from_utf8_lossy(msg).into_owned();
                TermEvent::Reply(Reply::Gfx {
                    id,
                    ok: msg == "OK",
                    msg,
                })
            }),
            StrKind::Dcs => s.strip_prefix(b">|").map(|v| {
                TermEvent::Reply(Reply::XtVersion(String::from_utf8_lossy(v).into_owned()))
            }),
            StrKind::Osc => s
                .strip_prefix(b"22;")
                .map(|v| TermEvent::Reply(Reply::Osc22(String::from_utf8_lossy(v).into_owned()))),
        };
        out.extend(ev);
    }
}

fn event_kind(t: u32) -> KeyKind {
    match t {
        2 => KeyKind::Repeat,
        3 => KeyKind::Release,
        _ => KeyKind::Press,
    }
}

/// Maps a legacy C0 control byte to a key.
fn control_key(b: u8) -> Option<(KeyCode, Mods)> {
    let ctrl = Mods(Mods::CTRL);
    Some(match b {
        0x0d => (KeyCode::Enter, Mods::NONE),
        0x09 => (KeyCode::Tab, Mods::NONE),
        0x7f | 0x08 => (KeyCode::Backspace, Mods::NONE),
        0x1b => (KeyCode::Escape, Mods::NONE),
        0x00 => (KeyCode::Char(' '), ctrl),
        0x01..=0x1a => (KeyCode::Char((b'a' + b - 1) as char), ctrl),
        // What kitty sends for Ctrl+Backslash, Ctrl+] and Ctrl+/ without the kitty protocol.
        0x1c => (KeyCode::Char('\\'), ctrl),
        0x1d => (KeyCode::Char(']'), ctrl),
        0x1f => (KeyCode::Char('/'), ctrl),
        _ => return None,
    })
}

fn mouse(p: &Params, release: bool) -> Option<TermEvent> {
    let b = p.get(0, 0);
    let (x, y) = (p.get(1, 0), p.get(2, 0));
    let mut mods = 0;
    if b & 4 != 0 {
        mods |= Mods::SHIFT;
    }
    if b & 8 != 0 {
        mods |= Mods::ALT;
    }
    if b & 16 != 0 {
        mods |= Mods::CTRL;
    }
    let (button, kind) = if b & 256 != 0 {
        (MouseButton::None, MouseKind::Leave)
    } else if b & 64 != 0 {
        let w = match b & 3 {
            0 => MouseButton::WheelUp,
            1 => MouseButton::WheelDown,
            2 => MouseButton::WheelLeft,
            _ => MouseButton::WheelRight,
        };
        if release {
            return None;
        }
        (w, MouseKind::Press)
    } else if b & 128 != 0 {
        return None; // buttons 8–11 (back/forward): unused
    } else {
        let button = match b & 3 {
            0 => MouseButton::Left,
            1 => MouseButton::Middle,
            2 => MouseButton::Right,
            _ => MouseButton::None,
        };
        let kind = if b & 32 != 0 {
            MouseKind::Motion
        } else if release {
            MouseKind::Release
        } else {
            MouseKind::Press
        };
        (button, kind)
    };
    Some(TermEvent::Mouse(MouseEvent {
        x,
        y,
        button,
        kind,
        mods: Mods(mods),
    }))
}

/// CSI parameters, separated by `;`. Each has sub-parameters separated by `:`, and an
/// empty sub-parameter is `None`.
struct Params(Vec<Vec<Option<u32>>>);

impl Params {
    fn parse(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self(Vec::new());
        }
        Self(
            bytes
                .split(|&b| b == b';')
                .map(|param| {
                    param
                        .split(|&b| b == b':')
                        .map(|sub| {
                            std::str::from_utf8(sub)
                                .ok()
                                .and_then(|s| s.parse::<u32>().ok())
                        })
                        .collect()
                })
                .collect(),
        )
    }

    fn opt(&self, i: usize, j: usize) -> Option<u32> {
        self.0.get(i)?.get(j).copied().flatten()
    }

    fn get(&self, i: usize, j: usize) -> u32 {
        self.opt(i, j).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_with(kitty: bool, bytes: &[u8]) -> Vec<TermEvent> {
        let mut p = Parser::new();
        p.set_kitty_kbd(kitty);
        let mut out = Vec::new();
        p.feed(bytes, &mut out);
        out
    }

    fn parse(bytes: &[u8]) -> Vec<TermEvent> {
        parse_with(true, bytes)
    }

    fn key(key: KeyCode, mods: u8, kind: KeyKind, text: Option<&str>) -> TermEvent {
        TermEvent::Key(KeyEvent {
            key,
            mods: Mods(mods),
            kind,
            text: text.map(str::to_owned),
            base: None,
            legacy: false,
        })
    }

    fn lkey(key: KeyCode, mods: u8) -> TermEvent {
        TermEvent::Key(KeyEvent::legacy(key, Mods(mods)))
    }

    fn mouse_ev(x: u32, y: u32, button: MouseButton, kind: MouseKind) -> TermEvent {
        TermEvent::Mouse(MouseEvent {
            x,
            y,
            button,
            kind,
            mods: Mods::NONE,
        })
    }

    use KeyKind::{Press, Release};

    #[test]
    fn startup_probe_reply() {
        let bytes = b"\x1bP>|kitty(0.47.4)\x1b\\\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[?2026;2$y\x1b[?2048;2$y\x1b[?1016;2$y\x1b[?0u\x1b[4;798;1280t\x1b[6;19;10t\x1b]22;0\x1b\\\x1b[?62;52;c";
        let r = |r| TermEvent::Reply(r);
        assert_eq!(
            parse(bytes),
            vec![
                r(Reply::XtVersion("kitty(0.47.4)".into())),
                r(Reply::Gfx {
                    id: 31,
                    ok: true,
                    msg: "OK".into()
                }),
                r(Reply::Gfx {
                    id: 32,
                    ok: true,
                    msg: "OK".into()
                }),
                r(Reply::Decrpm {
                    mode: 2026,
                    value: 2
                }),
                r(Reply::Decrpm {
                    mode: 2048,
                    value: 2
                }),
                r(Reply::Decrpm {
                    mode: 1016,
                    value: 2
                }),
                r(Reply::KittyKbd(0)),
                r(Reply::TextAreaPx { h: 798, w: 1280 }),
                r(Reply::CellPx { h: 19, w: 10 }),
                r(Reply::Osc22("0".into())),
                r(Reply::Da1(vec![62, 52])),
            ]
        );
    }

    #[test]
    fn mouse_fixtures() {
        use MouseButton::*;
        use MouseKind::*;
        assert_eq!(parse(b"\x1b[<35;5;7M"), vec![mouse_ev(5, 7, None, Motion)]);
        assert_eq!(
            parse(b"\x1b[<0;10;19M\x1b[<0;10;19m"),
            vec![
                mouse_ev(10, 19, Left, Press),
                mouse_ev(10, 19, Left, Release)
            ]
        );
        assert_eq!(
            parse(b"\x1b[<2;100;50M\x1b[<2;100;50m"),
            vec![
                mouse_ev(100, 50, Right, Press),
                mouse_ev(100, 50, Right, Release)
            ]
        );
        assert_eq!(
            parse(b"\x1b[<64;100;50M"),
            vec![mouse_ev(100, 50, WheelUp, Press)]
        );
        assert_eq!(
            parse(b"\x1b[<65;100;50M"),
            vec![mouse_ev(100, 50, WheelDown, Press)]
        );
        assert_eq!(
            parse(b"\x1b[<288;100;50M"),
            vec![mouse_ev(100, 50, None, Leave)]
        );
        // Drag with left held: motion bit + button 0.
        assert_eq!(
            parse(b"\x1b[<32;11;20M"),
            vec![mouse_ev(11, 20, Left, Motion)]
        );
        // Ctrl+wheel.
        assert_eq!(
            parse(b"\x1b[<80;1;2M"),
            vec![TermEvent::Mouse(MouseEvent {
                x: 1,
                y: 2,
                button: WheelUp,
                kind: Press,
                mods: Mods(Mods::CTRL)
            })]
        );
    }

    #[test]
    fn keyboard_fixtures() {
        assert_eq!(
            parse(b"\x1b[97;;97u"),
            vec![key(KeyCode::Char('a'), 0, Press, Some("a"))]
        );
        assert_eq!(
            parse(b"\x1b[97;1:3u"),
            vec![key(KeyCode::Char('a'), 0, Release, None)]
        );
        assert_eq!(
            parse(b"\x1b[57441;2u"),
            vec![key(KeyCode::Modifier, 1, Press, None)]
        );
        assert_eq!(
            parse(b"\x1b[98:66;2;66u"),
            vec![key(KeyCode::Char('b'), 1, Press, Some("B"))]
        );
        assert_eq!(
            parse(b"\x1b[57441;1:3u"),
            vec![key(KeyCode::Modifier, 0, Release, None)]
        );
        assert_eq!(
            parse(b"\x1b[13u"),
            vec![key(KeyCode::Enter, 0, Press, None)]
        );
        assert_eq!(
            parse(b"\x1b[13;1:3u"),
            vec![key(KeyCode::Enter, 0, Release, None)]
        );
        assert_eq!(
            parse(b"\x1b[127u"),
            vec![key(KeyCode::Backspace, 0, Press, None)]
        );
        assert_eq!(
            parse(b"\x1b[27u"),
            vec![key(KeyCode::Escape, 0, Press, None)]
        );
        assert_eq!(parse(b"\x1b[D"), vec![key(KeyCode::Left, 0, Press, None)]);
        assert_eq!(
            parse(b"\x1b[1;1:3D"),
            vec![key(KeyCode::Left, 0, Release, None)]
        );
        assert_eq!(
            parse(b"\x1b[57442;5u\x1b[99;5u"),
            vec![
                key(KeyCode::Modifier, 4, Press, None),
                key(KeyCode::Char('c'), 4, Press, None)
            ]
        );
        assert_eq!(parse(b"\x1b[9;2u"), vec![key(KeyCode::Tab, 1, Press, None)]);
        // Base-layout key is kept for physical_key.
        let TermEvent::Key(k) = &parse(b"\x1b[1092::97;;1092u")[0] else {
            panic!()
        };
        assert_eq!((k.key, k.base), (KeyCode::Char('ф'), Some('a')));
    }

    #[test]
    fn send_text_and_paste() {
        assert_eq!(
            parse(b"xyz\x1b[200~pasted\x1b[201~"),
            vec![
                TermEvent::Text("xyz".into()),
                TermEvent::Paste("pasted".into())
            ]
        );
        assert_eq!(
            parse(b"\x1b[200~a\x1b[Ab\x1b[201~"),
            vec![TermEvent::Paste("a\x1b[Ab".into())]
        );
    }

    #[test]
    fn resize_report() {
        assert_eq!(
            parse(b"\x1b[48;31;100;589;1000t"),
            vec![TermEvent::Resize {
                rows: 31,
                cols: 100,
                ypx: 589,
                xpx: 1000
            }]
        );
    }

    #[test]
    fn split_read() {
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed(b"\x1b[<0;1", &mut out);
        assert!(out.is_empty());
        p.feed(b"0;19M", &mut out);
        assert_eq!(
            out,
            vec![mouse_ev(10, 19, MouseButton::Left, MouseKind::Press)]
        );
    }

    #[test]
    fn lone_escape_flushes_on_timeout() {
        let mut p = Parser::new();
        let mut out = Vec::new();
        p.feed(b"\x1b", &mut out);
        assert!(out.is_empty());
        assert!(p.esc_pending());
        p.flush_timeout(&mut out);
        assert_eq!(out, vec![lkey(KeyCode::Escape, 0)]);
        assert!(!p.esc_pending());
        // Parser is back in ground state.
        p.feed(b"q", &mut out);
        assert_eq!(out.last(), Some(&TermEvent::Text("q".into())));
    }

    #[test]
    fn decrpm_does_not_stall() {
        assert_eq!(
            parse(b"\x1b[?2026;2$yA"),
            vec![
                TermEvent::Reply(Reply::Decrpm {
                    mode: 2026,
                    value: 2
                }),
                TermEvent::Text("A".into())
            ]
        );
        // Unknown sequences are dropped, not stalled on.
        assert_eq!(
            parse(b"\x1b[>1;2;3q\x1b[5nB"),
            vec![TermEvent::Text("B".into())]
        );
    }

    #[test]
    fn gfx_error_reply() {
        let bytes = b"\x1b_Gi=104,p=1;EBADF:Failed to open file for graphics transmission with error: [2] No such file or directory\x1b\\";
        assert_eq!(
            parse(bytes),
            vec![TermEvent::Reply(Reply::Gfx {
                id: 104,
                ok: false,
                msg: "EBADF:Failed to open file for graphics transmission with error: [2] No such file or directory".into()
            })]
        );
    }

    #[test]
    fn legacy_encodings() {
        assert_eq!(
            parse_with(false, b"\x03"),
            vec![lkey(KeyCode::Char('c'), 4)]
        );
        assert_eq!(parse_with(false, b"\x1b[1;5A"), vec![lkey(KeyCode::Up, 4)]);
        assert_eq!(parse_with(false, b"\x1bOP"), vec![lkey(KeyCode::F(1), 0)]);
        assert_eq!(
            parse_with(false, b"\x1bx"),
            vec![lkey(KeyCode::Char('x'), 2)]
        );
        assert_eq!(
            parse_with(false, b"\r\x7f\t"),
            vec![
                lkey(KeyCode::Enter, 0),
                lkey(KeyCode::Backspace, 0),
                lkey(KeyCode::Tab, 0)
            ]
        );
        assert_eq!(
            parse_with(false, b"\x1b[3~"),
            vec![lkey(KeyCode::Delete, 0)]
        );
        assert_eq!(
            parse_with(false, b"\x1b[Z"),
            vec![lkey(KeyCode::Tab, Mods::SHIFT)]
        );
        assert_eq!(
            parse_with(false, "héllo €".as_bytes()),
            vec![TermEvent::Text("héllo €".into())]
        );
        assert_eq!(
            parse(b"\x1b[I\x1b[O"),
            vec![TermEvent::Focus(true), TermEvent::Focus(false)]
        );
    }

    #[test]
    fn oversize_paste_is_dropped_not_typed() {
        let mut p = Parser::new();
        p.set_kitty_kbd(true);
        p.set_paste_cap(16);
        let mut out = Vec::new();
        // 40 bytes of "r" (an app shortcut) in a paste over the 16-byte cap.
        p.feed(b"\x1b[200~", &mut out);
        p.feed(&[b'r'; 40], &mut out);
        assert!(
            out.is_empty() && p.paste_pending(),
            "still inside the paste"
        );
        // The terminator, split across reads, ends it; nothing was typed.
        p.feed(b"\x1b[20", &mut out);
        p.feed(b"1~x", &mut out);
        assert!(!p.paste_pending());
        assert_eq!(out, vec![TermEvent::Text("x".into())]);
        // An oversize paste that never ends is dropped on timeout too, not replayed.
        let mut out = Vec::new();
        p.feed(b"\x1b[200~", &mut out);
        p.feed(&[b'r'; 40], &mut out);
        p.abort_paste(&mut out);
        assert!(out.is_empty() && !p.paste_pending());
        // A normal paste below the cap still works afterwards.
        p.feed(b"\x1b[200~hi\x1b[201~", &mut out);
        assert_eq!(out, vec![TermEvent::Paste("hi".into())]);
    }

    #[test]
    fn paste_abort_on_timeout_reparses() {
        let mut p = Parser::new();
        p.set_kitty_kbd(true);
        let mut out = Vec::new();
        p.feed(b"\x1b[200~x\x1b[<0;1;2M", &mut out);
        assert!(out.is_empty());
        p.abort_paste(&mut out);
        assert_eq!(
            out,
            vec![
                TermEvent::Text("x".into()),
                mouse_ev(1, 2, MouseButton::Left, MouseKind::Press)
            ]
        );
        assert!(!p.paste_pending());
    }

    /// Merge adjacent `Text` events: run boundaries depend on read boundaries.
    fn normalise(evs: Vec<TermEvent>) -> Vec<TermEvent> {
        let mut out: Vec<TermEvent> = Vec::new();
        for e in evs {
            if let (Some(TermEvent::Text(a)), TermEvent::Text(b)) = (out.last_mut(), &e) {
                a.push_str(b);
                continue;
            }
            out.push(e);
        }
        out
    }

    #[test]
    fn byte_by_byte_equals_whole_buffer() {
        let corpus: Vec<&[u8]> = vec![
            b"\x1bP>|kitty(0.47.4)\x1b\\\x1b_Gi=31;OK\x1b\\\x1b_Gi=32;OK\x1b\\\x1b[?2026;2$y\x1b[?2048;2$y\x1b[?1016;2$y\x1b[?0u\x1b[4;798;1280t\x1b[6;19;10t\x1b]22;0\x1b\\\x1b[?62;52;c",
            b"\x1b[<35;0;0M\x1b[<35;5;7M\x1b[<0;10;19M\x1b[<0;10;19m\x1b[<64;100;50M\x1b[<288;100;50M",
            b"\x1b[97;;97u\x1b[97;1:3u\x1b[57441;2u\x1b[98:66;2;66u\x1b[57441;1:3u\x1b[13u\x1b[D\x1b[1;1:3D",
            b"xyz\x1b[200~pasted \x1b[A\x1b[201~tail",
            "h\u{e9}llo \u{20ac} \x1bx\x03\x1bOP\x1b[1;5A\x1b[48;31;100;589;1000t".as_bytes(),
            b"\x1b_Gi=104,p=1;EBADF:nope\x1b\\\x1b]22;text\x07\x1b[I\x1b[O",
            b"\x1b]52;junk\x1bZ\x1b[?u\x1b[>q\x1b[3;5~",
        ];
        // Deterministic pseudo-random concatenations too.
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut cases: Vec<Vec<u8>> = corpus.iter().map(|c| c.to_vec()).collect();
        for _ in 0..200 {
            let mut buf = Vec::new();
            for _ in 0..4 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                buf.extend_from_slice(corpus[(seed % corpus.len() as u64) as usize]);
            }
            cases.push(buf);
        }
        for case in cases {
            let whole = normalise(parse(&case));
            let mut p = Parser::new();
            p.set_kitty_kbd(true);
            let mut out = Vec::new();
            for b in &case {
                p.feed(std::slice::from_ref(b), &mut out);
            }
            assert_eq!(
                normalise(out),
                whole,
                "case {:?}",
                String::from_utf8_lossy(&case)
            );
        }
    }
}

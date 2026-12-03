//! Terminal input: byte parser (`parser`) and egui translation (`translate`).

pub mod keys;
pub mod parser;
pub mod translate;

pub use parser::Parser;
pub use translate::Translator;

#[derive(Clone, Debug, PartialEq)]
pub enum TermEvent {
    Key(KeyEvent),
    /// Printable text from the legacy (non-CSI-u) path, e.g. `kitty @ send-text`.
    Text(String),
    Mouse(MouseEvent),
    Paste(String),
    Focus(bool),
    /// In-band resize report (mode 2048).
    Resize {
        rows: u16,
        cols: u16,
        ypx: u16,
        xpx: u16,
    },
    Reply(Reply),
}

#[derive(Clone, Debug, PartialEq)]
pub struct KeyEvent {
    pub key: KeyCode,
    pub mods: Mods,
    pub kind: KeyKind,
    /// Associated text (kitty flag 16), already decoded from code points.
    pub text: Option<String>,
    /// Base-layout key (kitty flag 4), used for `physical_key`.
    pub base: Option<char>,
    /// Came from a legacy encoding: no release will follow.
    pub legacy: bool,
}

impl KeyEvent {
    pub fn press(key: KeyCode, mods: Mods) -> Self {
        Self {
            key,
            mods,
            kind: KeyKind::Press,
            text: None,
            base: None,
            legacy: false,
        }
    }

    pub fn legacy(key: KeyCode, mods: Mods) -> Self {
        Self {
            legacy: true,
            ..Self::press(key, mods)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyKind {
    Press,
    Repeat,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Insert,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
    /// A modifier key itself (kitty codes 57441..=57454); only updates modifiers.
    Modifier,
    Unknown(u32),
}

/// SHIFT 1, ALT 2, CTRL 4, SUPER 8 (kitty's value minus 1, lock bits masked off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mods(pub u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const SHIFT: u8 = 1;
    pub const ALT: u8 = 2;
    pub const CTRL: u8 = 4;
    pub const SUPER: u8 = 8;

    /// From a kitty/xterm modifier parameter (1 + bits).
    pub fn from_param(p: u32) -> Mods {
        Mods((p.saturating_sub(1) & 0x0f) as u8)
    }
    pub fn shift(self) -> bool {
        self.0 & Self::SHIFT != 0
    }
    pub fn alt(self) -> bool {
        self.0 & Self::ALT != 0
    }
    pub fn ctrl(self) -> bool {
        self.0 & Self::CTRL != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEvent {
    pub x: u32,
    pub y: u32,
    pub button: MouseButton,
    pub kind: MouseKind,
    pub mods: Mods,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Press,
    Release,
    Motion,
    Leave,
}

/// Replies to queries (probe or later).
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// `ESC _ G i=<id>[,…];<msg> ESC \`
    Gfx { id: u32, ok: bool, msg: String },
    /// DECRPM `CSI ? mode ; value $ y`
    Decrpm { mode: u16, value: u8 },
    /// `CSI ? flags u`
    KittyKbd(u32),
    /// `CSI 4 ; h ; w t`
    TextAreaPx { h: u32, w: u32 },
    /// `CSI 6 ; h ; w t`
    CellPx { h: u32, w: u32 },
    /// `CSI ? … c`
    Da1(Vec<u16>),
    /// `DCS > | … ST`
    XtVersion(String),
    /// `OSC 22 ; … ST`
    Osc22(String),
}

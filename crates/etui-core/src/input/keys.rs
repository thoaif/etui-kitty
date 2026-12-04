//! Key-code tables that map terminal encodings to `KeyCode`, and `KeyCode` to `egui::Key`.

use super::KeyCode;

/// Maps a kitty CSI-u key number to a `KeyCode`.
pub fn from_kitty_code(code: u32) -> KeyCode {
    match code {
        13 => KeyCode::Enter,
        9 => KeyCode::Tab,
        127 | 8 => KeyCode::Backspace,
        27 => KeyCode::Escape,
        // F13..F35
        57376..=57398 => KeyCode::F((code - 57376 + 13) as u8),
        // Keypad digits and operators.
        57399..=57408 => KeyCode::Char(char::from(b'0' + (code - 57399) as u8)),
        57409 => KeyCode::Char('.'),
        57410 => KeyCode::Char('/'),
        57411 => KeyCode::Char('*'),
        57412 => KeyCode::Char('-'),
        57413 => KeyCode::Char('+'),
        57414 => KeyCode::Enter,
        57415 => KeyCode::Char('='),
        57416 => KeyCode::Char(','),
        57417 => KeyCode::Left,
        57418 => KeyCode::Right,
        57419 => KeyCode::Up,
        57420 => KeyCode::Down,
        57421 => KeyCode::PageUp,
        57422 => KeyCode::PageDown,
        57423 => KeyCode::Home,
        57424 => KeyCode::End,
        57425 => KeyCode::Insert,
        57426 => KeyCode::Delete,
        // Left/right Shift, Ctrl, Alt, Super, Hyper, Meta, ISO level 3/5 shift.
        57441..=57454 => KeyCode::Modifier,
        c if c >= 57344 => KeyCode::Unknown(c),
        c => char::from_u32(c).map_or(KeyCode::Unknown(c), KeyCode::Char),
    }
}

/// Maps the number of a `CSI <n> ~` sequence to a `KeyCode`.
pub fn from_tilde(n: u32) -> Option<KeyCode> {
    Some(match n {
        2 => KeyCode::Insert,
        3 => KeyCode::Delete,
        5 => KeyCode::PageUp,
        6 => KeyCode::PageDown,
        1 | 7 => KeyCode::Home,
        4 | 8 => KeyCode::End,
        11..=15 => KeyCode::F((n - 10) as u8),
        17..=21 => KeyCode::F((n - 11) as u8),
        23 | 24 => KeyCode::F((n - 12) as u8),
        _ => return None,
    })
}

/// Maps the final letter of `CSI [1;mods] <final>` or `SS3 <final>` to a `KeyCode`.
pub fn from_letter(f: u8) -> Option<KeyCode> {
    Some(match f {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P' => KeyCode::F(1),
        b'Q' => KeyCode::F(2),
        b'R' => KeyCode::F(3),
        b'S' => KeyCode::F(4),
        _ => return None,
    })
}

/// The unshifted key of a character typed with Shift on a US layout: `'?'` gives `'/'`
/// and `'P'` gives `'p'`. Returns `None` for characters typed without Shift.
pub fn unshift_us(c: char) -> Option<char> {
    Some(match c {
        'A'..='Z' => c.to_ascii_lowercase(),
        '!' => '1',
        '@' => '2',
        '#' => '3',
        '$' => '4',
        '%' => '5',
        '^' => '6',
        '&' => '7',
        '*' => '8',
        '(' => '9',
        ')' => '0',
        '_' => '-',
        '+' => '=',
        '{' => '[',
        '}' => ']',
        '|' => '\\',
        ':' => ';',
        '"' => '\'',
        '<' => ',',
        '>' => '.',
        '?' => '/',
        '~' => '`',
        _ => return None,
    })
}

pub fn to_egui(key: KeyCode) -> Option<egui::Key> {
    use egui::Key;
    Some(match key {
        KeyCode::Char(c) => return Key::from_name(&c.to_lowercase().to_string()),
        KeyCode::Enter => Key::Enter,
        KeyCode::Tab => Key::Tab,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Escape => Key::Escape,
        KeyCode::Insert => Key::Insert,
        KeyCode::Delete => Key::Delete,
        KeyCode::Left => Key::ArrowLeft,
        KeyCode::Right => Key::ArrowRight,
        KeyCode::Up => Key::ArrowUp,
        KeyCode::Down => Key::ArrowDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::F(n) => return Key::from_name(&format!("F{n}")),
        KeyCode::Modifier | KeyCode::Unknown(_) => return None,
    })
}

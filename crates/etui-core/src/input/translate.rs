//! Translates `TermEvent`s into `egui::Event`s.

use egui::{Event, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, TouchPhase};

use super::keys;
use super::{KeyCode, KeyEvent, KeyKind, Mods, MouseButton, MouseEvent, MouseKind, TermEvent};
use crate::driver::Geometry;

const BUTTONS: [PointerButton; 3] = [
    PointerButton::Primary,
    PointerButton::Secondary,
    PointerButton::Middle,
];

#[derive(Debug)]
pub struct Translator {
    /// The origin of pixel mouse coordinates: 0 in kitty, which was checked, and assumed
    /// to be 1 elsewhere.
    px_base: u32,
    /// True when mode 1016 (SGR pixel mouse) is active. Otherwise coordinates are 1-based
    /// cells.
    mouse_px: bool,
    /// The kitty keyboard protocol is active, so releases arrive on their own.
    kitty_kbd: bool,
    cell_w: u32,
    cell_h: u32,
    mods: Modifiers,
    pointer: Option<Pos2>,
    /// The buttons we have forwarded a press for but no release yet, in the order Primary,
    /// Secondary, Middle.
    held: [bool; 3],
    /// What Ctrl+V pastes, which is the app's last copy. `None` lets Ctrl+V through as a
    /// key.
    clipboard: Option<String>,
}

impl Translator {
    pub fn new(px_base: u32, mouse_px: bool, kitty_kbd: bool) -> Self {
        Self {
            px_base,
            mouse_px,
            kitty_kbd,
            cell_w: 8,
            cell_h: 16,
            mods: Modifiers::NONE,
            pointer: None,
            held: [false; 3],
            clipboard: None,
        }
    }

    /// Sets the text that Ctrl+V pastes as `Event::Paste`, because terminals do not paste
    /// on Ctrl+V.
    pub fn set_clipboard(&mut self, text: Option<String>) {
        self.clipboard = text;
    }

    pub fn set_geometry(&mut self, g: &Geometry) {
        self.cell_w = g.cell_w;
        self.cell_h = g.cell_h;
    }

    pub fn modifiers(&self) -> Modifiers {
        self.mods
    }

    pub fn translate(&mut self, ev: &TermEvent, ppp: f32, out: &mut Vec<Event>) {
        match ev {
            TermEvent::Key(k) => self.key(k, out),
            TermEvent::Text(s) => {
                for c in s.chars() {
                    let k = KeyEvent {
                        text: Some(c.to_string()),
                        ..KeyEvent::legacy(KeyCode::Char(c), Mods::NONE)
                    };
                    self.key(&k, out);
                }
            }
            TermEvent::Paste(s) => out.push(Event::Paste(s.clone())),
            TermEvent::Mouse(m) => self.mouse(m, ppp, out),
            TermEvent::Focus(f) => {
                out.push(Event::WindowFocused(*f));
                if !f {
                    self.pointer = None;
                    out.push(Event::PointerGone);
                }
            }
            TermEvent::Resize { .. } | TermEvent::Reply(_) => {}
        }
    }

    fn set_mods(&mut self, m: Mods, out: &mut Vec<Event>) {
        let mods = Modifiers {
            alt: m.alt(),
            ctrl: m.ctrl(),
            shift: m.shift(),
            mac_cmd: false,
            command: m.ctrl(),
        };
        if mods != self.mods {
            self.mods = mods;
            out.push(Event::ModifiersChanged(mods));
        }
    }

    fn key(&mut self, k: &KeyEvent, out: &mut Vec<Event>) {
        self.set_mods(k.mods, out);
        if k.key == KeyCode::Modifier {
            return;
        }
        let mut modifiers = self.mods;
        let pressed = k.kind != KeyKind::Release;
        let mut key = keys::to_egui(k.key);
        // A legacy encoding sends a shifted character ('?', '!', 'P'), not the key and
        // Shift. Report the key with Shift (US layout) as the kitty protocol does, so that
        // shortcuts like Shift+/ and Shift+1 work. The text is sent as it is.
        if k.legacy
            && let KeyCode::Char(c) = k.key
            && let Some(base) = keys::unshift_us(c)
        {
            key = keys::to_egui(KeyCode::Char(base));
            modifiers.shift = true;
        }
        if let Some(key) = key
            && modifiers.command_only()
            && matches!(key, egui::Key::C | egui::Key::X)
        {
            if pressed {
                out.push(if key == egui::Key::C {
                    Event::Copy
                } else {
                    Event::Cut
                });
            }
            return;
        }
        if key == Some(egui::Key::V)
            && modifiers.command_only()
            && let Some(text) = &self.clipboard
        {
            if pressed {
                out.push(Event::Paste(text.clone()));
            }
            return;
        }
        if let Some(key) = key {
            out.push(Event::Key {
                key,
                physical_key: k.base.and_then(|c| keys::to_egui(KeyCode::Char(c))),
                pressed,
                repeat: false,
                modifiers,
            });
        }
        if pressed
            && k.key != KeyCode::Enter
            && !modifiers.ctrl
            && let Some(t) = &k.text
            && !t.is_empty()
            && !t.chars().any(char::is_control)
        {
            out.push(Event::Text(t.clone()));
        }
        // Legacy encodings never report releases, so synthesise one.
        if pressed
            && (k.legacy || !self.kitty_kbd)
            && let Some(key) = key
        {
            out.push(Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers,
            });
        }
    }

    fn mouse_pos(&self, m: &MouseEvent, ppp: f32) -> Pos2 {
        if self.mouse_px {
            Pos2::new(
                m.x.saturating_sub(self.px_base) as f32 / ppp,
                m.y.saturating_sub(self.px_base) as f32 / ppp,
            )
        } else {
            // Convert 1-based cells to the centre of the cell.
            let x = m.x.saturating_sub(1) as f32 * self.cell_w as f32 + self.cell_w as f32 / 2.0;
            let y = m.y.saturating_sub(1) as f32 * self.cell_h as f32 + self.cell_h as f32 / 2.0;
            Pos2::new(x / ppp, y / ppp)
        }
    }

    fn move_to(&mut self, pos: Pos2, out: &mut Vec<Event>) {
        if self.pointer != Some(pos) {
            self.pointer = Some(pos);
            out.push(Event::PointerMoved(pos));
        }
    }

    fn mouse(&mut self, m: &MouseEvent, ppp: f32, out: &mut Vec<Event>) {
        self.set_mods(m.mods, out);
        let modifiers = self.mods;
        if m.kind == MouseKind::Leave {
            self.pointer = None;
            out.push(Event::PointerGone);
            return;
        }
        let pos = self.mouse_pos(m, ppp);
        let wheel = match m.button {
            MouseButton::WheelUp => Some(egui::vec2(0.0, 1.0)),
            MouseButton::WheelDown => Some(egui::vec2(0.0, -1.0)),
            MouseButton::WheelLeft => Some(egui::vec2(1.0, 0.0)),
            MouseButton::WheelRight => Some(egui::vec2(-1.0, 0.0)),
            _ => None,
        };
        if let Some(delta) = wheel {
            self.move_to(pos, out);
            out.push(Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta,
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers,
            });
            return;
        }
        match m.kind {
            MouseKind::Motion => {
                if m.button == MouseButton::None {
                    // The terminal says no button is held, so a release got lost, for
                    // example because it happened outside the window. Release what we
                    // still think is down, where the pointer last was, before moving.
                    let at = self.pointer.unwrap_or(pos);
                    for (i, button) in BUTTONS.into_iter().enumerate() {
                        if std::mem::take(&mut self.held[i]) {
                            out.push(Event::PointerButton {
                                pos: at,
                                button,
                                pressed: false,
                                modifiers,
                            });
                        }
                    }
                }
                self.pointer = Some(pos);
                out.push(Event::PointerMoved(pos));
            }
            MouseKind::Press | MouseKind::Release => {
                let (i, button) = match m.button {
                    MouseButton::Left => (0, PointerButton::Primary),
                    MouseButton::Right => (1, PointerButton::Secondary),
                    MouseButton::Middle => (2, PointerButton::Middle),
                    _ => return,
                };
                let pressed = m.kind == MouseKind::Press;
                self.held[i] = pressed;
                self.move_to(pos, out);
                out.push(Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                });
            }
            MouseKind::Leave => unreachable!(),
        }
    }

    /// Drops every `PointerMoved` whose next event is another `PointerMoved`.
    pub fn coalesce_motion(events: &mut Vec<Event>) {
        let mut i = 0;
        while i + 1 < events.len() {
            if matches!(events[i], Event::PointerMoved(_))
                && matches!(events[i + 1], Event::PointerMoved(_))
            {
                events.remove(i);
            } else {
                i += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Parser;
    use egui::Key;

    fn run(t: &mut Translator, bytes: &[u8], kitty: bool, ppp: f32) -> Vec<Event> {
        let mut p = Parser::new();
        p.set_kitty_kbd(kitty);
        let mut evs = Vec::new();
        p.feed(bytes, &mut evs);
        let mut out = Vec::new();
        for e in &evs {
            t.translate(e, ppp, &mut out);
        }
        out
    }

    fn kitty() -> Translator {
        Translator::new(0, true, true)
    }

    fn key(key: Key, pressed: bool, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn plain_letter() {
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x1b[97;;97u", true, 1.0),
            vec![key(Key::A, true, Modifiers::NONE), Event::Text("a".into())]
        );
        assert_eq!(
            run(&mut t, b"\x1b[97;1:3u", true, 1.0),
            vec![key(Key::A, false, Modifiers::NONE)]
        );
    }

    #[test]
    fn shifted_letter() {
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x1b[98:66;2;66u", true, 1.0),
            vec![
                Event::ModifiersChanged(Modifiers::SHIFT),
                key(Key::B, true, Modifiers::SHIFT),
                Event::Text("B".into())
            ]
        );
    }

    #[test]
    fn ctrl_c_is_copy() {
        let mut t = kitty();
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            run(&mut t, b"\x1b[99;5u", true, 1.0),
            vec![Event::ModifiersChanged(ctrl), Event::Copy]
        );
        // Ctrl+X becomes Cut, and its release emits nothing.
        assert_eq!(run(&mut t, b"\x1b[120;5u", true, 1.0), vec![Event::Cut]);
        assert_eq!(run(&mut t, b"\x1b[99;5:3u", true, 1.0), vec![]);
    }

    #[test]
    fn ctrl_v_pastes_clipboard() {
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        };
        // Nothing copied yet: Ctrl+V is just a key.
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x1b[118;5u", true, 1.0),
            vec![Event::ModifiersChanged(ctrl), key(Key::V, true, ctrl)]
        );
        let mut t = kitty();
        t.set_clipboard(Some("x".into()));
        assert_eq!(
            run(&mut t, b"\x1b[118;5u", true, 1.0),
            vec![Event::ModifiersChanged(ctrl), Event::Paste("x".into())]
        );
        // Its release is swallowed; plain v still types.
        assert_eq!(run(&mut t, b"\x1b[118;5:3u", true, 1.0), vec![]);
        assert_eq!(
            run(&mut t, b"\x1b[118;1;118u", true, 1.0),
            vec![
                Event::ModifiersChanged(Modifiers::NONE),
                key(Key::V, true, Modifiers::NONE),
                Event::Text("v".into())
            ]
        );
    }

    #[test]
    fn enter_has_no_text() {
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x1b[13u", true, 1.0),
            vec![key(Key::Enter, true, Modifiers::NONE)]
        );
    }

    #[test]
    fn pointer_button_in_points() {
        let mut t = kitty();
        let out = run(&mut t, b"\x1b[<0;10;19M", true, 1.1176);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], Event::PointerMoved(_)));
        let Event::PointerButton {
            pos,
            button,
            pressed,
            ..
        } = out[1]
        else {
            panic!("{out:?}")
        };
        assert!(
            (pos.x - 8.95).abs() < 0.01 && (pos.y - 17.0).abs() < 0.01,
            "{pos:?}"
        );
        assert_eq!((button, pressed), (PointerButton::Primary, true));
        // Release at the same place is always forwarded, without a move.
        let out = run(&mut t, b"\x1b[<0;10;19m", true, 1.1176);
        assert!(matches!(
            out[..],
            [Event::PointerButton { pressed: false, .. }]
        ));
    }

    #[test]
    fn wheel_and_leave() {
        let mut t = kitty();
        let out = run(&mut t, b"\x1b[<64;100;50M", true, 1.0);
        assert_eq!(
            out[1],
            Event::MouseWheel {
                unit: MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 1.0),
                phase: TouchPhase::Move,
                source: MouseWheelSource::Wheel,
                modifiers: Modifiers::NONE
            }
        );
        let out = run(&mut t, b"\x1b[<65;100;50M", true, 1.0);
        assert!(
            matches!(out[..], [Event::MouseWheel { delta, .. }] if delta == egui::vec2(0.0, -1.0))
        );
        assert_eq!(
            run(&mut t, b"\x1b[<288;100;50M", true, 1.0),
            vec![Event::PointerGone]
        );
    }

    #[test]
    fn motion_without_buttons_releases_a_stuck_button() {
        let mut t = kitty();
        // Press at (10,19); the release is lost; then a "no button" motion report arrives.
        run(&mut t, b"\x1b[<0;10;19M", true, 1.0);
        let out = run(&mut t, b"\x1b[<35;50;60M", true, 1.0);
        assert_eq!(
            out,
            vec![
                Event::PointerButton {
                    pos: Pos2::new(10.0, 19.0),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE
                },
                Event::PointerMoved(Pos2::new(50.0, 60.0)),
            ]
        );
        // Nothing held any more: plain motion stays plain.
        let out = run(&mut t, b"\x1b[<35;51;60M", true, 1.0);
        assert_eq!(out, vec![Event::PointerMoved(Pos2::new(51.0, 60.0))]);
        // A drag (motion with the button reported) does not release.
        run(&mut t, b"\x1b[<0;10;19M", true, 1.0);
        let out = run(&mut t, b"\x1b[<32;12;19M", true, 1.0);
        assert_eq!(out, vec![Event::PointerMoved(Pos2::new(12.0, 19.0))]);
    }

    #[test]
    fn motions_coalesce() {
        let mut t = kitty();
        let mut out = run(
            &mut t,
            b"\x1b[<35;1;1M\x1b[<35;2;2M\x1b[<35;3;3M",
            true,
            1.0,
        );
        assert_eq!(out.len(), 3);
        Translator::coalesce_motion(&mut out);
        assert_eq!(out, vec![Event::PointerMoved(Pos2::new(3.0, 3.0))]);
    }

    #[test]
    fn legacy_text_press_release() {
        let mut t = Translator::new(1, true, false);
        assert_eq!(
            run(&mut t, b"x", false, 1.0),
            vec![
                key(Key::X, true, Modifiers::NONE),
                Event::Text("x".into()),
                key(Key::X, false, Modifiers::NONE)
            ]
        );
        // Legacy Backspace from send-text in kitty-kbd mode still gets a release.
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x7f", true, 1.0),
            vec![
                key(Key::Backspace, true, Modifiers::NONE),
                key(Key::Backspace, false, Modifiers::NONE)
            ]
        );
    }

    #[test]
    fn legacy_shifted_characters_are_keys_with_shift() {
        let mut t = Translator::new(1, true, false);
        let shift = Modifiers::SHIFT;
        for (bytes, k, text) in [
            (&b"?"[..], Key::Slash, "?"),
            (b"!", Key::Num1, "!"),
            (b"P", Key::P, "P"),
            (b"}", Key::CloseBracket, "}"),
        ] {
            assert_eq!(
                run(&mut t, bytes, false, 1.0),
                vec![
                    key(k, true, shift),
                    Event::Text(text.into()),
                    key(k, false, shift)
                ],
                "{text}"
            );
        }
        // Unshifted characters are unchanged.
        assert_eq!(
            run(&mut t, b"/", false, 1.0),
            vec![
                key(Key::Slash, true, Modifiers::NONE),
                Event::Text("/".into()),
                key(Key::Slash, false, Modifiers::NONE)
            ]
        );
        // Ctrl+] arrives as 0x1d.
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::NONE
        };
        assert_eq!(
            run(&mut t, b"\x1d", false, 1.0),
            vec![
                Event::ModifiersChanged(ctrl),
                key(Key::CloseBracket, true, ctrl),
                key(Key::CloseBracket, false, ctrl)
            ]
        );
    }

    #[test]
    fn paste_and_focus() {
        let mut t = kitty();
        assert_eq!(
            run(&mut t, b"\x1b[200~ pasted\x1b[201~", true, 1.0),
            vec![Event::Paste(" pasted".into())]
        );
        assert_eq!(
            run(&mut t, b"\x1b[O", true, 1.0),
            vec![Event::WindowFocused(false), Event::PointerGone]
        );
    }
}

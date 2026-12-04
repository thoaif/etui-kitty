//! Turns egui's `PlatformOutput` into terminal control bytes: an OSC 52 copy and an OSC 22
//! pointer shape.

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use egui::{
    CursorIcon, OrderedViewportIdMap, OutputCommand, PlatformOutput, ViewportCommand, ViewportId,
};

pub struct Platform {
    osc22: bool,
    log_events: bool,
    cursor: CursorIcon,
    /// The last text the app copied, kept as an internal clipboard for Ctrl+V.
    last_copy: Option<String>,
    copies: u64,
}

impl Platform {
    pub fn new(osc22: bool, log_events: bool) -> Self {
        Self {
            osc22,
            log_events,
            cursor: CursorIcon::Default,
            last_copy: None,
            copies: 0,
        }
    }

    pub fn handle(&mut self, out: &PlatformOutput, ctrl: &mut Vec<u8>) {
        for cmd in &out.commands {
            match cmd {
                OutputCommand::CopyText(s) => {
                    eprintln!("[platform] copy {} bytes", s.len());
                    ctrl.extend_from_slice(&osc52(s));
                    self.last_copy = Some(s.clone());
                    self.copies += 1;
                }
                other => {
                    if self.log_events {
                        eprintln!("[platform] ignored {other:?}");
                    }
                }
            }
        }
        if out.cursor_icon != self.cursor {
            self.cursor = out.cursor_icon;
            let name = css_cursor(out.cursor_icon);
            eprintln!("[platform] cursor={name}");
            if self.osc22 {
                ctrl.extend_from_slice(format!("\x1b]22;{name}\x1b\\").as_bytes());
            }
        }
        if self.log_events {
            for ev in &out.events {
                eprintln!("[event] {ev:?}");
            }
        }
    }

    /// The last text the app copied, if any.
    pub fn clipboard(&self) -> Option<&str> {
        self.last_copy.as_deref()
    }

    /// How many copies there have been so far. Comparing counts tells the caller about a
    /// new copy without comparing the text.
    pub fn copy_count(&self) -> u64 {
        self.copies
    }

    /// Restores the default pointer if we ever changed it.
    pub fn reset_bytes(&self) -> Vec<u8> {
        if self.osc22 {
            b"\x1b]22;\x1b\\".to_vec()
        } else {
            Vec::new()
        }
    }

    /// True when the ROOT viewport asked to close and did not cancel that.
    pub fn wants_close(vo: &OrderedViewportIdMap<egui::ViewportOutput>) -> bool {
        vo.get(&ViewportId::ROOT).is_some_and(|v| {
            v.commands.contains(&ViewportCommand::Close)
                && !v.commands.contains(&ViewportCommand::CancelClose)
        })
    }
}

pub fn osc52(text: &str) -> Vec<u8> {
    format!(
        "\x1b]52;c;{}\x1b\\",
        BASE64_STANDARD.encode(text.as_bytes())
    )
    .into_bytes()
}

pub fn css_cursor(c: CursorIcon) -> &'static str {
    use CursorIcon::*;
    match c {
        Default | None | ContextMenu => "default",
        Help => "help",
        PointingHand => "pointer",
        Progress => "progress",
        Wait => "wait",
        Cell => "cell",
        Crosshair => "crosshair",
        Text => "text",
        VerticalText => "vertical-text",
        Alias => "alias",
        Copy => "copy",
        Move | AllScroll => "move",
        NoDrop => "no-drop",
        NotAllowed => "not-allowed",
        Grab => "grab",
        Grabbing => "grabbing",
        ResizeHorizontal | ResizeColumn => "ew-resize",
        ResizeVertical | ResizeRow => "ns-resize",
        ResizeNeSw => "nesw-resize",
        ResizeNwSe => "nwse-resize",
        ResizeEast => "e-resize",
        ResizeSouthEast => "se-resize",
        ResizeSouth => "s-resize",
        ResizeSouthWest => "sw-resize",
        ResizeWest => "w-resize",
        ResizeNorthWest => "nw-resize",
        ResizeNorth => "n-resize",
        ResizeNorthEast => "ne-resize",
        ZoomIn => "zoom-in",
        ZoomOut => "zoom-out",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc52_bytes() {
        assert_eq!(osc52("kitty"), b"\x1b]52;c;a2l0dHk=\x1b\\");
    }

    #[test]
    fn platform_remembers_copy() {
        let mut p = Platform::new(false, false);
        assert_eq!((p.clipboard(), p.copy_count()), (None, 0));
        let mut out = PlatformOutput::default();
        out.commands
            .push(OutputCommand::CopyText("some text".into()));
        let mut ctrl = Vec::new();
        p.handle(&out, &mut ctrl);
        assert_eq!(ctrl, osc52("some text"));
        assert_eq!((p.clipboard(), p.copy_count()), (Some("some text"), 1));
        // A pass without a copy keeps it.
        p.handle(&PlatformOutput::default(), &mut ctrl);
        assert_eq!((p.clipboard(), p.copy_count()), (Some("some text"), 1));
    }

    #[test]
    fn cursor_change_emits_osc22_once() {
        let mut p = Platform::new(true, false);
        let mut ctrl = Vec::new();
        let out = PlatformOutput {
            cursor_icon: CursorIcon::Text,
            ..Default::default()
        };
        p.handle(&out, &mut ctrl);
        assert_eq!(ctrl, b"\x1b]22;text\x1b\\");
        ctrl.clear();
        p.handle(&out, &mut ctrl);
        assert!(ctrl.is_empty());
    }
}

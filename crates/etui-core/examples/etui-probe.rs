//! Prints terminal state as `key=value` lines: XTVERSION, kitty keyboard flags, DECRQM for
//! the modes etui touches, and termios flags as found (before entering raw mode).
//! The test scripts run it to check that a session restored everything.

use std::fs::OpenOptions;
use std::time::Duration;

use etui_core::input::Parser;
use etui_core::probe::probe;
use rustix::termios::{LocalModes, OptionalActions, QueueSelector, tcflush, tcgetattr, tcsetattr};

const MODES: [u16; 9] = [1002, 1003, 1006, 1016, 1004, 2004, 2048, 1049, 25];

fn main() -> std::io::Result<()> {
    let mut tty = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
    let orig = tcgetattr(&tty)?;
    let lm = orig.local_modes;
    let mut raw = orig.clone();
    raw.make_raw();
    tcsetattr(&tty, OptionalActions::Now, &raw)?;
    // Ignore anything already queued, such as a late reply meant for the previous program.
    tcflush(&tty, QueueSelector::IFlush)?;
    let mut extra: String = MODES.iter().map(|m| format!("\x1b[?{m}$p")).collect();
    // A graphics query with a per-process id: its reply tells our DA1 fence apart from late
    // replies addressed to the program that ran before us.
    let gfx_id = 0x5052_0000 + (std::process::id() & 0xffff);
    extra.push_str(&format!("\x1b_Gi={gfx_id},s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"));
    let res = probe(
        &mut tty,
        &mut Parser::new(),
        extra.as_bytes(),
        &[gfx_id],
        Duration::from_secs(1),
        &|| false,
    );
    tcsetattr(&tty, OptionalActions::Now, &orig)?;
    let (caps, _) = res?;
    let flag = |f| u8::from(lm.contains(f));
    println!("xtversion={}", caps.xtversion.as_deref().unwrap_or("-"));
    println!(
        "kbd_flags={}",
        caps.kitty_kbd.map_or("-".into(), |f| f.to_string())
    );
    for m in MODES {
        println!(
            "mode_{m}={}",
            caps.decrpm.get(&m).map_or("-".into(), |v| v.to_string())
        );
    }
    println!("termios_icanon={}", flag(LocalModes::ICANON));
    println!("termios_echo={}", flag(LocalModes::ECHO));
    println!("termios_isig={}", flag(LocalModes::ISIG));
    let px = |p: Option<(u32, u32)>| p.map_or("-".into(), |(w, h)| format!("{w}x{h}"));
    println!("cell_px={}", px(caps.cell_px));
    println!("text_area_px={}", px(caps.text_area_px));
    println!("osc22={}", u8::from(caps.osc22));
    println!(
        "probe_ms={:.1} timed_out={}",
        caps.elapsed.as_secs_f64() * 1e3,
        caps.timed_out
    );
    Ok(())
}

# etui-kitty

Run [egui](https://github.com/emilk/egui) apps inside the [kitty](https://sw.kovidgoyal.net/kitty/)
terminal. The app is drawn with the kitty graphics protocol, so it looks exactly like egui:
real fonts, anti-aliased shapes, windows you can drag, images and custom painting.

![egui's own demo running in a kitty window](docs/screenshots/egui-demo.gif)

This is egui's own demo app, unmodified, running in a kitty window
([full-size still](docs/screenshots/egui-demo.png)). The clip was recorded in real time.

> **Status: early.** It works well in kitty on Linux, which is the only setup it has been
> tested on. The API will change, and it is not on crates.io yet.

## Quick start

You need Linux, kitty (tested with 0.47.4) and Rust 1.95 or newer. Clone this repository,
then run this from its root in a kitty window, not inside tmux:

```
cargo run --release -p etui-kitty --example egui_demo
```

Quit with Ctrl+Q.

## Writing an app

`etui_kitty::run` takes the closure an egui app is made of:

```rust
fn main() -> std::io::Result<()> {
    let mut name = String::from("kitty");
    let mut count = 0;
    etui_kitty::run(move |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Hello from egui, in a terminal");
            ui.horizontal(|ui| {
                ui.label("Your terminal:");
                ui.text_edit_singleline(&mut name);
            });
            if ui.button(format!("Clicked {count} times")).clicked() {
                count += 1;
            }
            ui.label(format!("Hello, {name}!"));
            if ui.button("Quit").clicked() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
        });
    })
}
```

![The hello example's source next to the running app, in two panes of one kitty window](docs/screenshots/hello.png)

Until the crates are published, depend on them from git. egui must be 0.37:

```toml
[dependencies]
etui-kitty = { git = "https://github.com/thoaif/etui-kitty" }
egui = "0.37"
```

For a setup hook, the terminal's geometry or your own frame rate, implement `etui_kitty::App`
and call `etui_kitty::run_app`. The [`egui_demo`](crates/etui-kitty/examples/egui_demo.rs)
example does this to install an image loader.

Things to know:

- **Quitting.** The app runs until it closes its viewport. egui maps Ctrl+Q to that by
  default. Ctrl+C is an ordinary key (egui's copy), not an interrupt.
- **Printing.** While the app runs, stdout and stderr are redirected so that prints cannot
  corrupt the screen. Set `ETUI_LOG=file` to keep them.
- **Emoji.** Enable egui's `monochrome_emoji_fonts` feature if your UI uses emoji.
  Without it they show as boxes.
- **Scale.** The default matches egui's text size to the terminal's line height. Set
  `ETUI_SCALE=1.5` to change it.

All the environment variables are listed in
[docs/architecture.md](docs/architecture.md#environment-variables).

## Examples

| Example | What it is |
|---|---|
| [`hello`](crates/etui-kitty/examples/hello.rs) | The code above. |
| [`egui_demo`](crates/etui-kitty/examples/egui_demo.rs) | egui's demo app (`egui_demo_lib`). |
| [`demo`](crates/etui-kitty/examples/demo/main.rs) | A small fixed UI used by the automated tests. |

```
cargo run --release -p etui-kitty --example hello
```

## How it works

Each time egui has something new to show, etui-kitty:

1. compares the new shapes with the ones it drew last, and rasterises again only the
   tiles around what changed, on the CPU at the terminal's pixel size;
2. hashes those tiles, which are aligned to character cells;
3. sends only the tiles that changed, each as a kitty image that replaces the old one in
   place.

With kitty on the same machine, pixels go through shared memory and only a short escape
sequence goes through the terminal: hovering a button writes about 100 bytes. Over SSH the
pixels are compressed and sent inline, which works but uses far more bandwidth. An idle app
uses no CPU.

Keyboard and mouse come from the kitty keyboard protocol and pixel-precise mouse reports.
The terminal is restored on exit, on a panic and on SIGTERM, SIGINT and SIGHUP.

[docs/architecture.md](docs/architecture.md) has the details, measurements and the test
setup.

## Limitations

- Linux and kitty only. Other terminals with the kitty graphics protocol, and macOS, are
  untested.
- It does not work inside tmux or other multiplexers.
- It runs closures and `etui_kitty::App`, not `eframe::App`.
- Text is pixels drawn in egui's fonts. The terminal's own text selection does not see it.
- egui is pinned to 0.37. The CPU rasteriser,
  [`hdrshot-egui-backend`](https://crates.io/crates/hdrshot-egui-backend), supports that
  version only.

The [full list](docs/architecture.md#limitations) is in the architecture notes.

## Repository layout

| Path | Contents |
|---|---|
| `crates/etui-core` | Terminal session, input parser, egui event translation, frame loop. Nothing specific to kitty graphics. |
| `crates/etui-kitty` | The kitty renderer and the `run` entry points. |
| `scripts/` | A test harness that drives a real kitty under Xvfb. |
| `docs/architecture.md` | How it works. |

## Development

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --check
```

`scripts/scenario-demo.sh` and `scripts/teardown-matrix.sh` run the `demo` example in kitty
under Xvfb and check screenshots, input handling and terminal restore. See
[Testing](docs/architecture.md#testing).

## Licence

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT licence](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for
inclusion in this work by you, as defined in the Apache-2.0 licence, shall be dual licensed
as above, without any additional terms or conditions.

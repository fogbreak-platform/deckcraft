//! Fogbreak Deck in the browser (wasm32): `<canvas data-host="page">` host over full `SlideApp`.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

#[cfg(target_arch = "wasm32")]
pub mod host_bridge;
#[cfg(target_arch = "wasm32")]
pub mod mount;
pub mod theme;

#[cfg(target_arch = "wasm32")]
pub use mount::mount_canvas;

#[cfg(target_arch = "wasm32")]
fn main() {
    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    if let Some(document) = web_sys::window().and_then(|w| w.document())
        && let Some(canvas) = host_bridge::find_auto_mount_canvas()
    {
        mount::boot_auto_mount(document, canvas);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-deck targets wasm32; build with `trunk build --release` inside fogbreak-overlay/");
}

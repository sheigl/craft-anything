//! Craft Anything in the browser: the session on this computer, and a small file viewer.
//!
//! Two pages, both drawn with egui in the page:
//!
//! - **My session** talks to `craft-anything-cli serve` on the computer over WebSocket (MCP):
//!   it shows what the daemon has open, and the questions and approvals waiting for the person,
//!   and answers them. All the rules (Clean room, consent, approvals) stay on the daemon; this
//!   page never reads a file or runs a program itself.
//! - **Look at a file** is the original standalone viewer: drop a file and the wasm-safe crates
//!   (formats, analysis, evidence) tell you what it is, entirely in the page.
//!
//! Build with `trunk build --release` from this directory; the site lands in `dist/web`.
//! URL flags: `?daemon=ws://host:port/mcp` picks the daemon (default `ws://127.0.0.1:8770/mcp`
//! on this computer, the page's own `/mcp` elsewhere); `?webgl` forces the WebGL2 backend.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
// The viewer and triage only run in the browser; natively they're compiled (and tested) but unused.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

pub mod client;
mod session_ui;
mod theme;
mod triage;
mod viewer;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(all(not(target_arch = "wasm32"), feature = "probe"))]
mod ws_native;
#[cfg(target_arch = "wasm32")]
mod ws_web;

#[cfg(target_arch = "wasm32")]
fn main() {
    web::start();
}

/// Natively the page has no canvas: with `--features probe` this is a small client that prints
/// the daemon's snapshot, which checks the same client code the browser runs.
#[cfg(not(target_arch = "wasm32"))]
fn main() {
    #[cfg(feature = "probe")]
    {
        let url = std::env::args().skip(1).find(|a| !a.starts_with('-')).unwrap_or_else(|| "ws://127.0.0.1:8770/mcp".to_string());
        if let Err(e) = probe(&url) {
            eprintln!("craft-anything-web: {e}");
            std::process::exit(1);
        }
    }
    #[cfg(not(feature = "probe"))]
    eprintln!("craft-anything-web only runs in the browser: build it with `trunk build --release` in apps/craft-anything-web");
}

#[cfg(all(not(target_arch = "wasm32"), feature = "probe"))]
fn probe(url: &str) -> Result<(), String> {
    use crate::client::Status;
    use std::time::{Duration, Instant};
    let transport = ws_native::connect(url)?;
    let mut client = client::Client::new(url, transport);
    let start = Instant::now();
    loop {
        let now = start.elapsed().as_secs_f64();
        client.poll(now);
        if let (Some(view), Some(inbox)) = (&client.view_data, &client.inbox_data) {
            println!("view:\n{view:#?}");
            println!("inbox:\n{inbox:#?}");
            if let Some(note) = client.recent_note(now) {
                println!("note: {note}");
            }
            return Ok(());
        }
        if let Status::Closed(why) = &client.status
            && !client.is_ready()
        {
            return Err(why.clone());
        }
        if let Some(error) = client.view_error.as_ref().or(client.inbox_error.as_ref()) {
            return Err(error.one_line());
        }
        if now > 20.0 {
            return Err(format!("no snapshot from {url} in 20 s"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

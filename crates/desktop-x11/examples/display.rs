//! What a display shows, read-only: geometry, the active window, three frames
//! and whether the picture changed, and one screenshot as a BMP.
//!
//! ```sh
//! cargo run -p skydive-desktop-x11 --example display -- [:99]
//! ```
//!
//! For validating a real session (`WSLg`, or any desktop): run it with the
//! session's `DISPLAY`. It injects nothing — no pointer, no key, no click. The
//! screenshot lands in `/tmp/skydive-display.bmp`; open it and see what the
//! backend sees.

use skydive_desktop::DesktopBackend;
use skydive_desktop_x11::X11Desktop;
use skydive_protocol::{BoottimeClock, CaptureCause, SessionId};
use std::sync::Arc;
use std::time::Duration;

fn main() -> std::process::ExitCode {
    let display = std::env::args().nth(1);
    let desktop = match X11Desktop::new(
        SessionId::new(),
        Arc::new(BoottimeClock::new()),
        display.as_deref(),
    ) {
        Ok(desktop) => desktop,
        Err(error) => {
            eprintln!("cannot open the display ({error})");
            return std::process::ExitCode::from(2);
        }
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime")
        .block_on(async {
            let first = desktop
                .capture(CaptureCause::TaskStarted)
                .await
                .expect("the screen is captured");
            println!(
                "display {}x{} pixels, keyframe {}, digest {:x?}",
                first.meta.pixel_width,
                first.meta.pixel_height,
                first.meta.keyframe,
                first.meta.content_hash
            );
            let window = &first.meta.window_snapshot;
            println!(
                "active window: id {:?}, class {:?}, title {:?}",
                window.window_id, window.app_class, window.window_title
            );
            write_bmp("/tmp/skydive-display.bmp", &first).expect("the screenshot is written");
            println!("screenshot: /tmp/skydive-display.bmp");

            let mut previous = first.meta.content_hash;
            for step in 1..=3 {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let frame = desktop
                    .capture(CaptureCause::ContentChanged)
                    .await
                    .expect("the screen is captured");
                let changed = frame.meta.content_hash != previous;
                previous = frame.meta.content_hash;
                println!("frame {step}: changed {changed}");
            }
        });
    std::process::ExitCode::SUCCESS
}

/// A BMP writer: no dependencies, one file, 24 bits per pixel, rows padded to
/// four bytes, written bottom row first, the way the format wants.
fn write_bmp(path: &str, frame: &skydive_desktop::CapturedFrame) -> Result<(), std::io::Error> {
    let width = frame.meta.pixel_width as usize;
    let height = frame.meta.pixel_height as usize;
    let row = (width * 3 + 3) & !3;
    let mut out = Vec::with_capacity(54 + row * height);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(u32::try_from(54 + row * height).unwrap_or(u32::MAX)).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&u32::try_from(width).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(&u32::try_from(height).unwrap_or(u32::MAX).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // no compression
    out.extend_from_slice(
        &u32::try_from(row * height)
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    out.extend_from_slice(&[0; 16]);
    for y in (0..height).rev() {
        for x in 0..width {
            let at = 4 * (y * width + x);
            out.push(frame.pixels[at + 2]); // BMP wants BGR
            out.push(frame.pixels[at + 1]);
            out.push(frame.pixels[at]);
        }
        out.resize(out.len() + (row - width * 3), 0);
    }
    std::fs::write(path, out)
}

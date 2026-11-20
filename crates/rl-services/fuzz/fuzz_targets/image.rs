//! Fuzz target: `image` — the image-header parsers (`jpeg_dimensions`,
//! `webp_dimensions` via `image_dimensions`, finding 017 item 3) on
//! ARBITRARY bytes: an asset preview is a file off disk or a URL body.
//!
//! Invariants: `detect_format` and every dimension parser are total —
//! `None` or dimensions, never a panic; and a detected format's parser
//! agrees with the direct feed (corrupt files with a valid magic reach
//! the parser directly).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_services::{detect_format, image_dimensions, ImageFormat};

fuzz_target!(|data: &[u8]| {
    // The product's path: sniff the magic, then parse.
    if let Some(f) = detect_format(data) {
        let _ = image_dimensions(f, data);
    }
    // A corrupt file with a valid magic still reaches its parser.
    for f in [ImageFormat::Jpeg, ImageFormat::Webp, ImageFormat::Png] {
        let _ = image_dimensions(f, data);
    }
});

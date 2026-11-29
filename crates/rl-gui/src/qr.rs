//! QR encoding off the UI thread (P5-B0-5, decision 2; PLAN §7.3 component kit 2).
//!
//! `qr_to_pixels` encodes a string with the `qrcode` crate (S0 added it to the
//! workspace deps + allowlist, the owner's sign-off) into an RGBA8 `SharedPixelBuffer`
//! ready for an `image` property (`slint::Image::from_rgba8`) — same contract as
//! `pixels::png_to_pixels` (pattern 18). Call it on a worker thread (a tokio task in
//! the app; a std::thread or a plain call in tests) and post the result back to the UI
//! thread with `slint::invoke_from_event_loop` (cookbook pattern 19).
//!
//! The symbol carries a 4-module white quiet zone (QR spec §7.4.1 — scanners need it),
//! so the bitmap stays scannable in BOTH themes: `KitQrView` never tints it.

use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Error reported by QR encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrError(String);

impl QrError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for QrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QrError {}

/// The white quiet-zone border around the symbol, in modules (QR spec §7.4.1).
const QUIET_ZONE: usize = 4;

/// Encode `text` into an RGBA8 pixel buffer ready for an `image` property.
///
/// Dark modules are black `(0, 0, 0, 255)`; light modules and the quiet zone are white
/// `(255, 255, 255, 255)`. Row-major, `width * height` entries. Fails (typed error, rule 5)
/// if the payload does not fit in any QR version.
pub fn qr_to_pixels(text: &str) -> Result<SharedPixelBuffer<Rgba8Pixel>, QrError> {
    let code = qrcode::QrCode::new(text.as_bytes())
        .map_err(|e| QrError::new(format!("encode failed: {e}")))?;
    let dim = code.width();
    let size = dim + 2 * QUIET_ZONE;
    let mut pixels = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let in_symbol =
                x >= QUIET_ZONE && y >= QUIET_ZONE && x < dim + QUIET_ZONE && y < dim + QUIET_ZONE;
            let dark = in_symbol && code[(x - QUIET_ZONE, y - QUIET_ZONE)] == qrcode::Color::Dark;
            if dark {
                pixels.extend_from_slice(&[0, 0, 0, 255]);
            } else {
                pixels.extend_from_slice(&[255, 255, 255, 255]);
            }
        }
    }
    Ok(SharedPixelBuffer::clone_from_slice(
        &pixels,
        size as u32,
        size as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The QR-spec finder pattern: 7×7 ring of dark, one ring of light, dark 3×3 core.
    const FINDER: [[bool; 7]; 7] = [
        [true, true, true, true, true, true, true],
        [true, false, false, false, false, false, true],
        [true, false, true, true, true, false, true],
        [true, false, true, true, true, false, true],
        [true, false, true, true, true, false, true],
        [true, false, false, false, false, false, true],
        [true, true, true, true, true, true, true],
    ];

    /// Read a module back out of the rendered buffer (the decode-back direction).
    fn module(buf: &SharedPixelBuffer<Rgba8Pixel>, x: usize, y: usize) -> bool {
        let pixels = buf.as_slice();
        // Black module: R channel 0; white: 255. No anti-aliasing in this renderer.
        pixels[y * buf.width() as usize + x].r == 0
    }

    #[test]
    fn encodes_a_known_string_and_decodes_back() {
        let text = "hello";
        let buf = qr_to_pixels(text).expect("encoding must succeed");
        let code = qrcode::QrCode::new(text.as_bytes()).expect("reference encode");
        let dim = code.width();

        // The buffer is the symbol plus the quiet zone on all sides.
        assert_eq!(
            (buf.width(), buf.height()),
            ((dim + 2 * QUIET_ZONE) as u32, (dim + 2 * QUIET_ZONE) as u32)
        );

        // Decode back: every rendered pixel equals the QR module underneath it.
        for y in 0..buf.height() as usize {
            for x in 0..buf.width() as usize {
                let in_symbol = x >= QUIET_ZONE
                    && y >= QUIET_ZONE
                    && x - QUIET_ZONE < dim
                    && y - QUIET_ZONE < dim;
                let expected_dark =
                    in_symbol && code[(x - QUIET_ZONE, y - QUIET_ZONE)] == qrcode::Color::Dark;
                assert_eq!(module(&buf, x, y), expected_dark, "pixel ({x}, {y})");
            }
        }
    }

    #[test]
    fn quiet_zone_is_white_in_all_four_corners() {
        let buf = qr_to_pixels("hello").expect("encoding must succeed");
        let w = buf.width() as usize;
        let h = buf.height() as usize;
        for corner in [(0, 0), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
            for dy in 0..QUIET_ZONE {
                for dx in 0..QUIET_ZONE {
                    let (x, y) = match (corner.0 > w / 2, corner.1 > h / 2) {
                        (true, true) => (corner.0 - dx, corner.1 - dy),
                        (true, false) => (corner.0 - dx, corner.1 + dy),
                        (false, true) => (corner.0 + dx, corner.1 - dy),
                        (false, false) => (corner.0 + dx, corner.1 + dy),
                    };
                    assert!(
                        !module(&buf, x, y),
                        "quiet zone pixel ({x}, {y}) must be white"
                    );
                }
            }
        }
    }

    #[test]
    fn finder_patterns_match_the_qr_spec_constant() {
        let buf = qr_to_pixels("hello").expect("encoding must succeed");
        let size = buf.width() as usize;
        let origin = (4, 4);
        for (fx, fy) in [
            (origin.0, origin.1),
            (size - 11, origin.1),
            (origin.0, size - 11),
        ] {
            for (dy, row) in FINDER.iter().enumerate() {
                for (dx, expected) in row.iter().enumerate() {
                    assert_eq!(
                        module(&buf, fx + dx, fy + dy),
                        *expected,
                        "finder module ({}, {})",
                        fx + dx,
                        fy + dy
                    );
                }
            }
        }
    }

    #[test]
    fn encoding_is_deterministic_and_payload_sensitive() {
        let a1 = qr_to_pixels("hello").expect("encoding must succeed");
        let a2 = qr_to_pixels("hello").expect("encoding must succeed");
        assert_eq!(a1.as_slice(), a2.as_slice());
        let b = qr_to_pixels("world").expect("encoding must succeed");
        assert_ne!(a1.as_slice(), b.as_slice());
    }

    #[test]
    fn rtm_uri_encodes_to_a_valid_symbol() {
        let buf = qr_to_pixels("raptoreum:RTM1q2cxk5u9w3mN7pL4vT8xHfEj6yBdArGZc").expect("ok");
        let side = buf.width();
        assert_eq!(side, buf.height());
        assert!(side % 2 == 1, "symbol + 8 quiet modules stays odd");
        assert!(module(&buf, 4, 4), "top-left finder corner is dark");
    }

    #[test]
    fn empty_string_still_encodes() {
        let buf = qr_to_pixels("").expect("the qrcode crate encodes the empty payload");
        assert_eq!(buf.width(), buf.height());
    }
}

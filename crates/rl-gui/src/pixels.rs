//! Image decoding off the UI thread (P5-B0-3 pattern 18).
//!
//! `png_to_pixels` decodes PNG bytes with the `image` crate (S0 sign-off,
//! The owner, 11-07) into a Slint-ready RGBA8 `SharedPixelBuffer`. Call it on a
//! worker thread (a tokio task in the app; a std::thread in tests) and post the
//! result back to the UI thread with `slint::invoke_from_event_loop`
//! (cookbook pattern 19).

use slint::{Rgba8Pixel, SharedPixelBuffer};

/// Error reported by image decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixelsError(String);

impl PixelsError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for PixelsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PixelsError {}

/// Decode PNG bytes into an RGBA8 pixel buffer ready for an `image` property
/// (`slint::Image::from_rgba8`). The caller is responsible for running this off
/// the UI thread.
pub fn png_to_pixels(data: &[u8]) -> Result<SharedPixelBuffer<Rgba8Pixel>, PixelsError> {
    let decoded = image::load_from_memory(data)
        .map_err(|e| PixelsError::new(format!("decode failed: {e}")))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Ok(SharedPixelBuffer::clone_from_slice(
        rgba.as_raw(),
        width,
        height,
    ))
}

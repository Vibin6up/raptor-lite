//! Clipboard behind a small trait (P5-B0-3 pattern 25, PLAN §7 closed lane).
//!
//! Screens fire their `copy-requested` callback; the view-model side calls
//! `Clipboard::copy_text` on the production `ArboardClipboard` (arboard, S0
//! sign-off, the owner, 11-07) or on a fake in tests. Copying is always an explicit
//! user action — nothing in this crate writes to the clipboard on its own.

/// Error reported by a [`Clipboard`] implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardError(String);

impl ClipboardError {
    /// Create a [`ClipboardError`] with a message.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ClipboardError {}

/// Abstraction over the system clipboard so tests can inject a fake (pattern 25).
pub trait Clipboard {
    /// Copy `text` to the system clipboard.
    fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError>;
}

/// The system clipboard via `arboard`. Construct it lazily: [`ArboardClipboard::new`]
/// fails in headless environments (no X11/Wayland session), and the caller decides
/// what that means — a "copy failed" status, never a panic.
pub struct ArboardClipboard {
    inner: arboard::Clipboard,
}

impl ArboardClipboard {
    /// Create the system clipboard. Fails in headless environments.
    pub fn new() -> Result<Self, ClipboardError> {
        let inner = arboard::Clipboard::new()
            .map_err(|e| ClipboardError::new(format!("clipboard unavailable: {e}")))?;
        Ok(Self { inner })
    }
}

impl Clipboard for ArboardClipboard {
    fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        self.inner
            .set_text(text)
            .map_err(|e| ClipboardError::new(format!("copy failed: {e}")))
    }
}

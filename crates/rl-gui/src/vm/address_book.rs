//! Address book screen (P5-A1-2 router stub; the address-book card fills this in).
//!
//! Stub: the screen shows its title only, until then. Formatting and data
//! live here (PLAN §7 rule 1: no business logic in `ui/screens/address_book.slint`).

use crate::vm::router::Screen;

/// The Address book screen view model (stub).
#[derive(Default)]
pub struct AddressBookVm;

impl AddressBookVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::AddressBook;

    /// The title the stub screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }
}

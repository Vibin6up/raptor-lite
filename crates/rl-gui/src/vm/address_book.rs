//! The Address book screen view model (P5-B2-2, PLAN §7.2 decisions 1–2):
//! the saved name + address pairs through `Core::address_book` /
//! `Core::set_label` (P5-C1-1) — add, edit, delete and pick-for-Send.
//!
//! Pure state — no Slint platform: the screen binds the `AddressBook` global
//! (`ui/screens/address-book.slint`) and [`sync_to_global`] writes it. All
//! formatting lives here (PLAN §7 rule 1); the screen is layout + bindings.
//!
//! Data flow (PLAN §4.5): the book load and every `set_label` write run on
//! the command thread through [`crate::core_handle::CoreHandle`]; the
//! results land as `VmResult::AddressBook` / `VmResult::BookWrite` and the
//! app VM applies them ([`crate::vm::AppVm::apply_address_book`] /
//! [`crate::vm::AppVm::apply_book_write`]). A successful write updates the
//! rows optimistically — a book write is a local DB change and Core emits no
//! event for it; a failed write keeps everything (the app VM toasts).
//!
//! Pick-for-Send (decision 2): a row's Send hands its address to the app VM
//! ([`crate::vm::AppVm::use_book_contact`]), which records it as the Send
//! screen's pre-filled recipient and pushes `Screen::Send`.
//!
//! Address validation is the same check Send uses: [`Address::parse`] against
//! the wallet chain's `Params` — the display form the book stores
//! (`set_label` stores the display string; `address_book` re-parses it).

use rl_core::{Address, Chain};

use crate::vm::router::Screen;
use crate::vm::tx_detail::params_for;
use crate::{AddressBook as AddressBookGlobal, App, BookEntry};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// One book row for the screen model (the VM builds it with the row's
/// index — the row actions carry the index back to the VM).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// The position in the book (0-based, book order).
    pub index: usize,
    /// The contact name (the book's label for the address).
    pub label: String,
    /// The address in its display form (the wallet chain's params).
    pub address: String,
}

/// A book write to issue through `Core::set_label` (P5-C1-1): `Some(label)`
/// upserts the row, `None` deletes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookWrite {
    /// The address the write touches.
    pub address: Address,
    /// The new label — or `None` to delete the row.
    pub label: Option<String>,
}

/// What the confirmation card is asking about (P5-FX-025): a silent
/// overwrite and an instant delete are refused — the write issues only when
/// the user accepts the question.
#[derive(Clone, Debug)]
enum PendingConfirm {
    /// Delete row `index` (the label is captured for the question).
    Delete {
        /// The row to delete (book order).
        index: usize,
        /// The row's current name (the question names it).
        label: String,
    },
    /// Re-save an address that already has a name: replace `existing`
    /// with `name`.
    Replace {
        /// The address (already in the book).
        address: Address,
        /// The name the address is already saved as.
        existing: String,
        /// The new name (validated by the form).
        name: String,
    },
}

/// The address book screen VM: the rows (book order), the add/edit form
/// (name + address + their validation lines) and the in-flight flag for a
/// `set_label` write.
pub struct AddressBookVm {
    /// The wallet's chain (gui.toml): the address display form.
    network: Chain,
    /// The book rows (address → label), in book order — the DB's
    /// `ORDER BY address` (the stored display strings).
    entries: Vec<(Address, String)>,
    /// The add/edit form is open (add = `form_index` `None`; edit =
    /// `Some(i)`).
    form_open: bool,
    /// Which row the form edits (`None` = a new contact).
    form_index: Option<usize>,
    /// The name field's text (the VM mirrors the field through the
    /// `name-edited` callback — a resync never clobbers typed text).
    form_name: String,
    /// The address field's text (mirrored through `address-edited`).
    form_address: String,
    /// The name field's validation line ("" = no error).
    form_name_error: String,
    /// The address field's validation line ("" = no error).
    form_address_error: String,
    /// True while a `set_label` write is in flight (the buttons stay
    /// disabled — cookbook pattern 24).
    in_flight: bool,
    /// The pending write (set by confirm/delete; consumed by
    /// [`Self::apply_write_result`]).
    pending_write: Option<BookWrite>,
    /// Close the form when the pending write lands (confirm opens it;
    /// delete does not).
    close_form_on_write: bool,
    /// The question the confirmation card shows (`None` = closed): a
    /// delete, or a replace of an already-saved name (P5-FX-025).
    pending_confirm: Option<PendingConfirm>,
}

impl Default for AddressBookVm {
    fn default() -> Self {
        Self {
            // Matches the gui.toml default (a gui.toml-less node is mainnet).
            network: Chain::Mainnet,
            entries: Vec::new(),
            form_open: false,
            form_index: None,
            form_name: String::new(),
            form_address: String::new(),
            form_name_error: String::new(),
            form_address_error: String::new(),
            in_flight: false,
            pending_write: None,
            close_form_on_write: false,
            pending_confirm: None,
        }
    }
}

impl AddressBookVm {
    /// The route this screen occupies.
    pub const SCREEN: Screen = Screen::AddressBook;

    /// The title the screen shows.
    #[must_use]
    pub const fn title() -> &'static str {
        Self::SCREEN.title()
    }

    /// A fresh model (mainnet display params, empty book, form closed).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The wallet's chain (gui.toml): the address display form.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
    }

    /// The wallet's chain (a copy out for the command-thread closure).
    #[must_use]
    pub fn network(&self) -> Chain {
        self.network
    }

    /// The `Core::address_book` result landed (book order — the VM keeps it;
    /// a corrupt book fails loudly in Core, never here).
    pub fn apply_book(&mut self, rows: Vec<(Address, String)>) {
        self.entries = rows;
    }

    /// The rows in book order (with their indices for the row actions).
    #[must_use]
    pub fn entries(&self) -> Vec<Entry> {
        let params = params_for(self.network);
        self.entries
            .iter()
            .enumerate()
            .map(|(i, (a, l))| Entry {
                index: i,
                label: l.clone(),
                address: a.display(params),
            })
            .collect()
    }

    /// True when the book has at least one row (the screen shows its
    /// placeholder instead of the list).
    #[must_use]
    pub fn has_entries(&self) -> bool {
        !self.entries.is_empty()
    }

    // ---- the add / edit form ----

    /// Open the add form (empty fields, errors clear).
    pub fn begin_add(&mut self) {
        self.form_open = true;
        self.form_index = None;
        self.form_name.clear();
        self.form_address.clear();
        self.form_name_error.clear();
        self.form_address_error.clear();
    }

    /// Open the edit form for row `i` (the address is fixed — editing
    /// changes only the name; out of range is a no-op).
    pub fn begin_edit(&mut self, i: usize) {
        let Some((a, l)) = self.entries.get(i) else {
            return;
        };
        self.form_open = true;
        self.form_index = Some(i);
        self.form_name = l.clone();
        self.form_address = a.display(params_for(self.network));
        self.form_name_error.clear();
        self.form_address_error.clear();
    }

    /// The name field's text (live — the error clears as soon as a name
    /// exists; a non-empty name that fails the check shows its error line
    /// immediately, P5-FX-025).
    pub fn set_form_name(&mut self, t: impl Into<String>) {
        self.form_name = t.into();
        if self.form_name.trim().is_empty() {
            return; // the error (if any) stays until a name exists
        }
        self.form_name_error = name_error(&self.form_name).unwrap_or_default();
    }

    /// The address field's text (live — validated against the wallet
    /// chain's params, the same check Send uses; an empty field stays
    /// error-free until a save attempt).
    pub fn set_form_address(&mut self, t: impl Into<String>) {
        self.form_address = t.into();
        self.form_address_error = if self.form_address.trim().is_empty() {
            String::new()
        } else {
            match Address::parse(&self.form_address, params_for(self.network)) {
                Ok(_) => String::new(),
                Err(_) => "Not a valid address".to_string(),
            }
        };
    }

    /// The name field's text (a copy out for [`sync_to_global`]).
    #[must_use]
    pub fn form_name(&self) -> &str {
        &self.form_name
    }

    /// The address field's text (a copy out for [`sync_to_global`]).
    #[must_use]
    pub fn form_address(&self) -> &str {
        &self.form_address
    }

    /// The name field's validation line.
    #[must_use]
    pub fn form_name_error(&self) -> &str {
        &self.form_name_error
    }

    /// The address field's validation line.
    #[must_use]
    pub fn form_address_error(&self) -> &str {
        &self.form_address_error
    }

    /// The form's heading ("New contact" / "Edit contact"; "" = closed).
    #[must_use]
    pub fn form_heading(&self) -> String {
        if !self.form_open {
            return String::new();
        }
        if self.form_index.is_some() {
            "Edit contact".to_string()
        } else {
            "New contact".to_string()
        }
    }

    /// The form is open.
    #[must_use]
    pub fn form_open(&self) -> bool {
        self.form_open
    }

    /// Edit mode fixes the address field (only the name changes).
    #[must_use]
    pub fn form_address_fixed(&self) -> bool {
        self.form_index.is_some()
    }

    /// Close the form without writing (Cancel).
    pub fn cancel_form(&mut self) {
        self.form_open = false;
        self.form_index = None;
        self.form_name.clear();
        self.form_address.clear();
        self.form_name_error.clear();
        self.form_address_error.clear();
    }

    /// The confirm (Save): validates name + address and returns the write to
    /// issue — or `None`. `None` means either an error line(s) is set (the
    /// form stays open) or a confirmation question opened (P5-FX-025: an
    /// add whose address is already saved asks "…already saved as
    /// `<name>`. Replace it?" before the write issues).
    pub fn confirm_form(&mut self) -> Option<BookWrite> {
        if !self.form_open {
            return None;
        }
        // The name check (mirrors Core's `set_label`, P5-FX-025): 1–64
        // visible characters, no control characters.
        if let Some(e) = name_error(&self.form_name) {
            self.form_name_error = e;
            return None;
        }
        let name = self.form_name.trim().to_string();
        let address = match self.form_index {
            // Edit: the address is the row's own (the field is fixed — it
            // parsed when the book loaded).
            Some(i) => self.entries.get(i)?.0.clone(),
            // Add: the address must parse (display form — the book stores
            // and re-parses it).
            None => match Address::parse(&self.form_address, params_for(self.network)) {
                Ok(a) => a,
                Err(_) => {
                    self.form_address_error = if self.form_address.trim().is_empty() {
                        "Address is required".to_string()
                    } else {
                        "Not a valid address".to_string()
                    };
                    return None;
                }
            },
        };
        // Add mode: an address that already has a name is an OVERWRITE —
        // ask first (P5-FX-025); the write issues only on accept_confirm.
        // (Edit mode renames the row's own address: nothing is overwritten.)
        if self.form_index.is_none()
            && let Some((_, existing)) = self.entries.iter().find(|(a, _)| *a == address)
        {
            self.pending_confirm = Some(PendingConfirm::Replace {
                address,
                existing: existing.clone(),
                name,
            });
            return None;
        }
        self.pending_write = Some(BookWrite {
            address,
            label: Some(name),
        });
        self.close_form_on_write = true;
        self.pending_write.clone()
    }

    /// A row's delete pressed: ask for confirmation first (P5-FX-025 —
    /// the old silent instant delete is gone). `true` = the question
    /// opened; `false` = out of range (a no-op, like the other row
    /// actions).
    pub fn request_delete(&mut self, i: usize) -> bool {
        let Some((_, l)) = self.entries.get(i) else {
            return false;
        };
        self.pending_confirm = Some(PendingConfirm::Delete {
            index: i,
            label: l.clone(),
        });
        self.close_form_on_write = false;
        true
    }

    // ---- the confirmation card (P5-FX-025) ----

    /// A confirmation question is open.
    #[must_use]
    pub fn confirm_open(&self) -> bool {
        self.pending_confirm.is_some()
    }

    /// The question the confirmation card shows ("" = closed).
    #[must_use]
    pub fn confirm_question(&self) -> String {
        match &self.pending_confirm {
            // The deleted label also leaves every history row that used
            // it (labels resolve through the book — say so up front).
            Some(PendingConfirm::Delete { label, .. }) => {
                format!("Delete {label}? The name will also disappear from history rows.")
            }
            // The card's verbatim wording.
            Some(PendingConfirm::Replace { existing, .. }) => {
                format!("This address is already saved as {existing}. Replace it?")
            }
            None => String::new(),
        }
    }

    /// The confirmation card's primary-button verb ("Delete" / "Replace").
    #[must_use]
    pub fn confirm_action(&self) -> &'static str {
        match &self.pending_confirm {
            Some(PendingConfirm::Delete { .. }) => "Delete",
            Some(PendingConfirm::Replace { .. }) => "Replace",
            None => "",
        }
    }

    /// The user accepted: resolve the pending question into the write to
    /// issue (`None` = no question was open). The write is also armed as
    /// the pending one, so when it lands `apply_write_result` applies the
    /// book update (the same arm as the form's Save path).
    pub fn accept_confirm(&mut self) -> Option<BookWrite> {
        let pending = self.pending_confirm.take()?;
        let write = match pending {
            PendingConfirm::Delete { index, .. } => {
                let (a, _) = self.entries.get(index)?;
                self.close_form_on_write = false;
                BookWrite {
                    address: a.clone(),
                    label: None,
                }
            }
            PendingConfirm::Replace { address, name, .. } => {
                self.close_form_on_write = true;
                BookWrite {
                    address,
                    label: Some(name),
                }
            }
        };
        self.pending_write = Some(write.clone());
        Some(write)
    }

    /// The user declined: drop the question (nothing is written; the form
    /// stays as it was).
    pub fn reject_confirm(&mut self) {
        self.pending_confirm = None;
    }

    // ---- write results ----

    /// A `set_label` write starts (the buttons stay disabled until it
    /// lands).
    pub fn begin_write(&mut self) {
        self.in_flight = true;
    }

    /// True while a write is in flight.
    #[must_use]
    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// The `Core::set_label` result for the pending write: `Ok` applies it
    /// to the rows (upsert / delete, book order kept) and closes the form
    /// when the confirm asked for it; `Err` keeps everything (the app VM
    /// toasts).
    pub fn apply_write_result(&mut self, res: Result<(), rl_core::api::CoreError>) {
        self.in_flight = false;
        let Some(write) = self.pending_write.take() else {
            return;
        };
        match res {
            Ok(()) => {
                let params = params_for(self.network);
                let display = write.address.display(params);
                self.entries.retain(|(a, _)| a.display(params) != display);
                if let Some(label) = write.label {
                    self.entries.push((write.address, label));
                }
                // Book order = the DB's ORDER BY address (display strings).
                self.entries.sort_by_key(|x| x.0.display(params));
                if self.close_form_on_write {
                    self.cancel_form();
                }
            }
            Err(e) => {
                tracing::error!("set_label failed: {e}");
            }
        }
    }
}

/// Write the `AddressBook` global from the VM (Slint thread): the rows
/// model, the form mirrors, the confirmation card and the busy flag.
pub fn sync_to_global(app: &App, vm: &AddressBookVm) {
    let g = app.global::<AddressBookGlobal>();
    let items: Vec<BookEntry> = vm
        .entries()
        .into_iter()
        .map(|e| BookEntry {
            index: e.index as i32,
            label: SharedString::from(e.label),
            address: SharedString::from(e.address),
        })
        .collect();
    g.set_rows(ModelRc::new(VecModel::from(items)));
    g.set_form_open(vm.form_open());
    g.set_form_heading(SharedString::from(vm.form_heading()));
    g.set_form_name(SharedString::from(vm.form_name()));
    g.set_form_address(SharedString::from(vm.form_address()));
    g.set_form_name_error(SharedString::from(vm.form_name_error()));
    g.set_form_address_error(SharedString::from(vm.form_address_error()));
    g.set_form_address_fixed(vm.form_address_fixed());
    g.set_confirm_open(vm.confirm_open());
    g.set_confirm_question(SharedString::from(vm.confirm_question()));
    g.set_confirm_action(SharedString::from(vm.confirm_action()));
    g.set_busy(vm.in_flight());
}

/// The name check mirrored from Core's `set_label` (P5-FX-025): 1–64
/// visible characters, no control characters. `None` = valid; `Some` = the
/// error line to show. Core stays the authority — this keeps the form's
/// live validation and its Save errors worded like Core's typed error.
fn name_error(name: &str) -> Option<String> {
    let t = name.trim();
    if t.is_empty() {
        Some("Name is required".to_string())
    } else if t.chars().count() > 64 {
        Some("Names are at most 64 characters".to_string())
    } else if t.chars().any(char::is_control) {
        Some("Names must not contain control characters".to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Params;

    /// The mainnet vector addresses (test-vectors/addresses/mainnet.json,
    /// node-captured — base58 only, ADR-0004): `0` = the P2PKH entry
    /// (Alice's row), `1` = the P2SH entry (Bob's row), anything else =
    /// `R9NVxTj2…` (the same mainnet vector the tx-detail tests use — the
    /// third distinct contact the add flow types).
    fn addr(which: u8) -> Address {
        let s = match which {
            0 => "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh", // p2pkh
            1 => "7eFgZY4h5zwPea6aeYaHeAv1pfG78HCLhx", // p2sh
            _ => "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ", // the tx-detail vector
        };
        Address::parse(s, &Params::MAINNET).expect("the mainnet vector parses")
    }

    /// Two sample rows in book order (address display string).
    fn sample_book() -> Vec<(Address, String)> {
        let alice = addr(0);
        let bob = addr(1);
        let mut rows = vec![(alice, "Alice".to_string()), (bob, "Bob".to_string())];
        rows.sort_by_key(|x| x.0.display(&Params::MAINNET));
        rows
    }

    #[test]
    fn entries_carry_the_index_and_the_display_form() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        assert!(vm.has_entries());
        let entries = vm.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, 0);
        assert_eq!(entries[1].index, 1);
        assert_eq!(entries[0].label, book[0].1.clone());
        assert_eq!(entries[1].label, book[1].1.clone());
        assert_eq!(entries[0].address, book[0].0.display(&Params::MAINNET));
    }

    #[test]
    fn add_flow_validates_and_confirms_the_write() {
        let mut vm = AddressBookVm::new();
        vm.begin_add();
        assert!(vm.form_open());
        assert_eq!(vm.form_heading(), "New contact");
        assert!(!vm.form_address_fixed());

        // Name: empty until the user types; the error clears on the first
        // non-empty text.
        assert!(vm.confirm_form().is_none(), "no name yet");
        assert_eq!(vm.form_name_error(), "Name is required");
        vm.set_form_name("Carol");
        assert_eq!(vm.form_name_error(), "");

        // Address: live validation (the same check Send uses).
        vm.set_form_address("hello world");
        assert_eq!(vm.form_address_error(), "Not a valid address");
        assert!(vm.confirm_form().is_none(), "bad address: no write");
        let good = addr(2).display(&Params::MAINNET);
        vm.set_form_address(&good);
        assert_eq!(vm.form_address_error(), "");

        // Trimmed name, parsed address (display round-trip).
        vm.set_form_name("  Carol  ");
        let write = vm.confirm_form().expect("the write is ready");
        assert_eq!(write.label.as_deref(), Some("Carol"));
        assert_eq!(write.address, addr(2));

        // The write lands: the row is added, the form closes.
        vm.begin_write();
        assert!(vm.in_flight());
        vm.apply_write_result(Ok(()));
        assert!(!vm.in_flight());
        assert!(!vm.form_open(), "the form closes on success");
        let entries = vm.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].label, "Carol");
    }

    #[test]
    fn confirm_with_no_address_says_required() {
        let mut vm = AddressBookVm::new();
        vm.begin_add();
        vm.set_form_name("Dana");
        assert!(vm.confirm_form().is_none(), "no address yet");
        assert_eq!(vm.form_address_error(), "Address is required");
    }

    #[test]
    fn edit_flow_prefills_and_keeps_the_rows_address() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        vm.begin_edit(0);
        assert!(vm.form_open());
        assert_eq!(vm.form_heading(), "Edit contact");
        assert!(vm.form_address_fixed());
        assert_eq!(vm.form_name(), book[0].1.clone());
        assert_eq!(vm.form_address(), book[0].0.display(&Params::MAINNET));

        // Editing renames: the write keeps the row's own address.
        vm.set_form_name("Alicia");
        let write = vm.confirm_form().expect("the write is ready");
        assert_eq!(write.address, book[0].0.clone());
        assert_eq!(write.label.as_deref(), Some("Alicia"));
        vm.begin_write();
        vm.apply_write_result(Ok(()));
        let entries = vm.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].label, "Alicia", "the row is relabelled");
        assert_eq!(entries[1].label, book[1].1.clone());
    }

    #[test]
    fn delete_asks_and_removes_the_row_on_accept() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        // A delete press asks first (P5-FX-025) — no write before the
        // answer.
        assert!(vm.request_delete(0), "the row exists");
        assert!(!vm.in_flight(), "no write before the answer");
        assert!(vm.confirm_open());
        assert_eq!(
            vm.confirm_question(),
            format!(
                "Delete {}? The name will also disappear from history rows.",
                book[0].1
            ),
            "the question names the contact"
        );
        assert_eq!(vm.confirm_action(), "Delete");
        // Accept: the delete write is ready and lands.
        let write = vm.accept_confirm().expect("the delete write is ready");
        assert_eq!(write.address, book[0].0.clone());
        assert_eq!(write.label, None);
        vm.begin_write();
        vm.apply_write_result(Ok(()));
        assert_eq!(vm.entries().len(), 1);
        assert_eq!(vm.entries()[0].label, book[1].1.clone());
        // Out of range: no question, nothing happens.
        assert!(!vm.request_delete(7), "out of range: a no-op");
        assert!(!vm.confirm_open());
    }

    #[test]
    fn a_rejected_delete_writes_nothing() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        assert!(vm.request_delete(0));
        vm.reject_confirm();
        assert!(!vm.confirm_open());
        assert!(!vm.in_flight(), "a rejected delete writes nothing");
        assert_eq!(vm.entries().len(), 2, "the row stays");
        assert!(vm.accept_confirm().is_none(), "nothing pending to accept");
    }

    #[test]
    fn a_failed_write_keeps_the_rows_and_the_form() {
        let mut vm = AddressBookVm::new();
        let before = sample_book();
        vm.apply_book(before.clone());
        vm.begin_edit(0);
        vm.set_form_name("Xena");
        let _ = vm.confirm_form().expect("the write is ready");
        vm.begin_write();
        vm.apply_write_result(Err(rl_core::api::CoreError::NotStarted));
        let after = vm.entries();
        assert_eq!(
            after.iter().map(|e| e.label.as_str()).collect::<Vec<_>>(),
            before.iter().map(|(_, l)| l.as_str()).collect::<Vec<_>>(),
            "a failed write changes nothing"
        );
        assert!(vm.form_open(), "the form stays open for a retry");
        assert!(!vm.in_flight());
    }

    #[test]
    fn an_upsert_asks_and_relabels_an_existing_row_in_place() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        // Re-label Alice's address under a new name: the address is already
        // saved, so Save asks instead of writing silently (P5-FX-025)…
        vm.begin_add();
        vm.set_form_name("Alice 2");
        let good = addr(0).display(&Params::MAINNET);
        vm.set_form_address(&good);
        assert!(vm.confirm_form().is_none(), "the overwrite asks first");
        assert!(vm.confirm_open());
        assert_eq!(
            vm.confirm_question(),
            "This address is already saved as Alice. Replace it?"
        );
        assert_eq!(vm.confirm_action(), "Replace");
        // …accept resolves the replace write…
        let write = vm.accept_confirm().expect("the replace write is ready");
        assert_eq!(write.address, addr(0));
        assert_eq!(write.label.as_deref(), Some("Alice 2"));
        vm.begin_write();
        vm.apply_write_result(Ok(()));
        let entries = vm.entries();
        assert_eq!(entries.len(), 2, "the upsert does not duplicate");
        let i = entries
            .iter()
            .position(|e| e.address == good)
            .expect("the row keeps its position");
        assert_eq!(entries[i].label, "Alice 2");
        assert_eq!(entries[1 - i].label, "Bob");
    }

    #[test]
    fn a_rejected_replace_writes_nothing() {
        let mut vm = AddressBookVm::new();
        let book = sample_book();
        vm.apply_book(book.clone());
        vm.begin_add();
        vm.set_form_name("Alice 2");
        vm.set_form_address(addr(0).display(&Params::MAINNET));
        assert!(vm.confirm_form().is_none(), "the overwrite asks first");
        assert!(vm.confirm_open());
        vm.reject_confirm();
        assert!(!vm.confirm_open());
        assert!(!vm.in_flight(), "a rejected replace writes nothing");
        let labels: Vec<String> = vm.entries().into_iter().map(|e| e.label).collect();
        assert_eq!(
            labels,
            book.iter().map(|(_, l)| l.clone()).collect::<Vec<_>>(),
            "the book is untouched"
        );
        assert!(vm.form_open(), "the form stays open for a retry");
    }

    #[test]
    fn names_allow_64_visible_chars_without_control_chars() {
        let mut vm = AddressBookVm::new();
        vm.begin_add();
        // A control character: flagged live…
        vm.set_form_name("Al\u{1}ice");
        assert_eq!(
            vm.form_name_error(),
            "Names must not contain control characters"
        );
        // …and refused at Save (no write issues).
        vm.set_form_address(addr(2).display(&Params::MAINNET));
        assert!(vm.confirm_form().is_none(), "the bad name blocks the write");
        assert_eq!(
            vm.form_name_error(),
            "Names must not contain control characters"
        );
        // 65 characters: too long (live)…
        vm.set_form_name("a".repeat(65));
        assert_eq!(vm.form_name_error(), "Names are at most 64 characters");
        // …64 characters is valid and the write is ready.
        vm.set_form_name("a".repeat(64));
        assert_eq!(vm.form_name_error(), "");
        assert!(vm.confirm_form().is_some(), "the 64-char name writes");
        vm.begin_write();
        vm.apply_write_result(Ok(()));
        assert!(!vm.form_open());
    }

    #[test]
    fn cancel_clears_the_form() {
        let mut vm = AddressBookVm::new();
        vm.begin_add();
        vm.set_form_name("Gone");
        vm.set_form_address("x");
        vm.cancel_form();
        assert!(!vm.form_open());
        assert_eq!(vm.form_name(), "");
        assert_eq!(vm.form_address(), "");
        assert_eq!(vm.form_heading(), "");
    }

    #[test]
    fn out_of_range_edit_is_a_noop() {
        let mut vm = AddressBookVm::new();
        vm.begin_edit(3);
        assert!(!vm.form_open(), "no row there");
    }
}

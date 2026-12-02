//! One plain sentence per error kind (P6-V29a, finding 044).
//!
//! The wallet's own sentences are clear; the weak spot was every place that
//! printed another layer's error text (`format!("…: {e}")`): a parser's
//! reason, a Core `Display`, an image decoder's message. Those sites now ask
//! this module for the sentence by error **kind**, and the raw error goes to
//! the `tracing` log here, never to the screen. A tester quotes the log in a
//! bug report; a user reads what happened and what to do.
//!
//! The rules every sentence keeps:
//! - say what happened, say whether money moved (where it could have), say
//!   what to do next;
//! - no library text, no quotes around the user's input (the input is never
//!   echoed at all);
//! - sentence case, no trailing period on a one-line message.
//!
//! Secrets: the raw error is logged only where its text cannot hold input
//! from a secret field (seed words, WIF / xprv, a password). Create, restore
//! and import carry a password plus words or a key, so they log the error
//! **kind** only (the `CoreError` variant's name, [`kind`]), never its
//! `Display` or `Debug`. An address, an amount, a payment link, an asset id
//! and a settings read are public data: their raw error is logged as is.
//!
//! The raw-error rule (`tests/it/ui_messages.rs`) scans the converted files:
//! a shown string built from `{e}` / `e.to_string()` outside this module and
//! the log calls fails the test.

use std::borrow::Cow;

use rl_core::api::{
    CoreError, RestoreSource, WALLET_DAT_COPIED_OPEN_WARNING, WALLET_DAT_ONE_WALLET_WARNING,
};
use rl_core::{Address, Chain, MetaSource, Params};

// ---------------------------------------------------------------------------
// addresses (the Send form, the asset Send form)

/// Any text that does not parse as an address.
pub const ADDRESS_INVALID: &str = "That isn't a Raptoreum address. Check it and try again";
/// A valid address of the other chain (a mainnet address in a regtest
/// wallet, or the reverse).
pub const ADDRESS_OTHER_NETWORK: &str =
    "That address is for a different Raptoreum network. Check it and try again";

/// The sentence for a typed address, `None` when it parses for `params`.
/// The parser's reason goes to the log at debug level (this runs on every
/// keystroke; an address is public).
#[must_use]
pub fn address_error(text: &str, params: &Params) -> Option<&'static str> {
    let e = Address::parse(text, params).err()?;
    tracing::debug!(error = %e, "address field: not an address for this network");
    Some(if parses_on_the_other_network(text, params) {
        ADDRESS_OTHER_NETWORK
    } else {
        ADDRESS_INVALID
    })
}

/// True when `text` is a valid address of the OTHER chain (the parser only
/// says "wrong prefix"; parsing against the other chain's params tells a
/// wrong-network address apart from a typo).
fn parses_on_the_other_network(text: &str, params: &Params) -> bool {
    let other = match params.chain {
        Chain::Mainnet => Params::REGTEST,
        Chain::Regtest => Params::MAINNET,
    };
    Address::parse(text, &other).is_ok()
}

// ---------------------------------------------------------------------------
// payment links (`raptoreum:` URIs)

/// The text does not start with the `raptoreum:` scheme.
pub const LINK_NOT_A_LINK: &str = "This isn't a Raptoreum payment link";
/// `raptoreum:` with nothing after it.
pub const LINK_NO_ADDRESS: &str = "This payment link has no address";
/// The link's address does not parse.
pub const LINK_ADDRESS_INVALID: &str = "This payment link has an invalid address";
/// The link's address is valid on the other chain.
pub const LINK_ADDRESS_OTHER_NETWORK: &str =
    "This payment link is for a different Raptoreum network";
/// An unknown `req-…` parameter (BIP-21: a condition we do not understand).
pub const LINK_UNKNOWN_REQUIREMENT: &str =
    "This payment link asks for something this wallet doesn't support";
/// `amount=` appears twice.
pub const LINK_AMOUNT_REPEATED: &str = "This payment link has more than one amount";
/// The link's amount is not a plain RTM decimal (≤ 8 places).
pub const LINK_AMOUNT_INVALID: &str = "This payment link has an invalid amount";
/// The link's amount is zero.
pub const LINK_AMOUNT_ZERO: &str = "This payment link asks for an amount of zero";

/// The sentence for a payment link's address, `None` when it parses.
#[must_use]
pub fn link_address_error(text: &str, params: &Params) -> Option<Cow<'static, str>> {
    let e = Address::parse(text, params).err()?;
    tracing::debug!(error = %e, "payment link: not an address for this network");
    Some(if parses_on_the_other_network(text, params) {
        crate::i18n::tr(LINK_ADDRESS_OTHER_NETWORK)
    } else {
        crate::i18n::tr(LINK_ADDRESS_INVALID)
    })
}

/// An unknown required parameter: the parameter's name goes to the log (a
/// link's parameter is not a secret), the sentence names none.
#[must_use]
pub fn link_unknown_requirement(param: &str) -> Cow<'static, str> {
    tracing::debug!(param, "payment link: unknown required parameter");
    crate::i18n::tr(LINK_UNKNOWN_REQUIREMENT)
}

// ---------------------------------------------------------------------------
// amounts (Send, Receive, the asset Send form; a payment link has its own)

/// Why an amount field's text is refused. Only the wording lives here: what
/// is accepted is `rl_core::amount`'s one rule (P6-V30), whose
/// [`AmountError`](rl_core::amount::AmountError) maps one to one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AmountProblem {
    /// Nothing to read (`""`, `"."`).
    Empty,
    /// Not `digits[.digits]` (`"1,5"`, `"abc"`, `"-1"`, `"1.2.3"`).
    NotANumber,
    /// More fraction digits than the unit has (8 for RTM; an asset's own).
    TooManyDecimals(u8),
    /// Beyond what the amount type holds.
    TooLarge,
}

impl From<rl_core::amount::AmountError> for AmountProblem {
    fn from(e: rl_core::amount::AmountError) -> Self {
        use rl_core::amount::AmountError;
        match e {
            AmountError::Empty => AmountProblem::Empty,
            AmountError::NotANumber => AmountProblem::NotANumber,
            AmountError::TooManyDecimals(d) => AmountProblem::TooManyDecimals(d),
            AmountError::TooLarge => AmountProblem::TooLarge,
        }
    }
}

impl AmountProblem {
    /// The error line for a refusal of the shared amount parser.
    #[must_use]
    pub fn of(e: rl_core::amount::AmountError) -> String {
        Self::from(e).message()
    }

    /// The field's error line.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            AmountProblem::Empty => crate::i18n::tr("Enter an amount").into_owned(),
            AmountProblem::NotANumber => crate::i18n::tr("Enter a number like 1.5").into_owned(),
            AmountProblem::TooManyDecimals(0) => {
                crate::i18n::tr("Enter a whole number").into_owned()
            }
            AmountProblem::TooManyDecimals(1) => {
                crate::i18n::tr("Use at most 1 decimal place").into_owned()
            }
            AmountProblem::TooManyDecimals(d) => {
                crate::i18n::tr_args("Use at most {} decimal places", &[&d.to_string()])
            }
            AmountProblem::TooLarge => crate::i18n::tr("Amount is too large").into_owned(),
        }
    }
}

/// A futures field (blocks / days / hours / minutes) beyond its range.
pub const NUMBER_TOO_LARGE: &str = "Number is too large";

/// The unique-ID field: a token that is not `5` or `7-9`.
pub const UNIQUE_ID_FORMAT: &str = "Use IDs like 5 or 7-9";
/// The unique-ID field: an id beyond 64 bits.
pub const UNIQUE_ID_TOO_LARGE: &str = "An ID is too large";
/// The unique-ID field: a range written high to low.
pub const UNIQUE_RANGE_ORDER: &str = "Write each range low to high, like 7-9";

// ---------------------------------------------------------------------------
// assets: verify and preview

/// A resolve that ended on a source weaker than Verified (the source's name
/// goes to the log).
#[must_use]
pub fn asset_not_verified(source: MetaSource) -> Cow<'static, str> {
    tracing::info!(%source, "asset verify: the server did not verify the metadata");
    crate::i18n::tr(
        "The server could not verify this asset. Sending stays off until it is verified",
    )
}

/// A failed "Verify this asset" resolve.
#[must_use]
pub fn asset_verify_failed(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "asset verify failed");
    match e {
        CoreError::NoElectrumServers => {
            crate::i18n::tr("No Electrum server is set. Add one in Settings, then try again")
        }
        _ => crate::i18n::tr("The asset couldn't be verified right now. Try again later"),
    }
}

/// A failed preview fetch (network, gateway, size or type refusal).
#[must_use]
pub fn preview_failed(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "asset preview failed");
    crate::i18n::tr("The preview couldn't be loaded. Try again later")
}

/// Preview bytes the image decoder refused.
#[must_use]
pub fn preview_not_an_image(e: &dyn std::fmt::Display) -> String {
    tracing::warn!(error = %e, "asset preview: the image did not decode");
    crate::i18n::tr("This preview isn't an image the wallet can show").into_owned()
}

/// "Allow previews" could not save the setting.
#[must_use]
pub fn previews_not_turned_on(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "asset preview: saving the previews setting failed");
    crate::i18n::tr("Couldn't turn on previews. Try again")
}

/// The consent sheet's gateway when the settings read failed: the sheet
/// reads "Load the preview from your IPFS gateway?".
#[must_use]
pub fn gateway_unknown(e: &CoreError) -> String {
    tracing::warn!(error = %e, "asset preview: reading the gateway setting failed");
    crate::i18n::tr("your IPFS gateway").into_owned()
}

// ---------------------------------------------------------------------------
// the smartnode collateral lock (P6-X88): Send's refusal, the Tools list

/// Send's line for a send only the locked smartnode collateral could pay:
/// Core's own sentence for `CoreError::CollateralLocked`, word for word (a
/// UI test pins the two together).
pub const COLLATERAL_LOCKED: &str = "Not enough funds: this send needs the locked smartnode collateral. Unlock it in Tools only if you mean to end that smartnode.";

/// Send's line for a send refused while the wallet's saved first-scan-pending
/// flag is set (`CoreError::FirstScanPending`, P6-X77-f1): Core's own
/// sentence, word for word (the send.rs test pins the two together, so the
/// GUI can never drift from the words Core prints).
pub const FIRST_SCAN_PENDING: &str = "The wallet is still syncing. You can send once it is synced.";

/// P6-X153: the same on Create asset's greyed Review.
pub const FIRST_SCAN_CREATE: &str =
    "The wallet is still syncing. You can create an asset once it is synced.";

/// P6-X153: Activity while the wallet's first scan runs (the list is not
/// whole yet).
pub const FIRST_SCAN_ACTIVITY: &str =
    "The wallet is still syncing. All your activity appears once it is synced.";

/// `text` in the user's language while `on`, else "".
#[must_use]
pub fn while_first_scan(on: bool, text: &'static str) -> slint::SharedString {
    if on {
        crate::i18n::tr(text).as_ref().into()
    } else {
        slint::SharedString::default()
    }
}

/// Core's refusal of a lock change for a coin that is no longer a
/// collateral (`Core::set_collateral_locked`), shown as it is.
pub const COLLATERAL_GONE: &str = "That coin is no longer a smartnode collateral in this wallet.";

/// The Tools collateral list's line for a refused lock change.
#[must_use]
pub fn collateral_change_failed(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "smartnode collateral: the lock change failed");
    match e {
        CoreError::Other(m) if m == COLLATERAL_GONE => crate::i18n::tr(COLLATERAL_GONE),
        _ => crate::i18n::tr("Couldn't change the collateral lock. Try again"),
    }
}

// ---------------------------------------------------------------------------
// onboarding: create, restore, import, the services screen

/// The flow a wallet-setup error came from (picks the catch-all sentence).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalletSetup {
    /// Create a new wallet.
    Create,
    /// Restore from words, an xpub or a file.
    Restore,
    /// Import a WIF key, a dumpwallet file or an xpub.
    Import,
}

/// A wallet already exists in the data folder (v0 runs one wallet per folder).
pub const WALLET_EXISTS: &str =
    "A wallet already exists in this folder. Restart Raptor Lite to open it";
/// Core's runtime is not up.
pub const SERVICE_NOT_RUNNING: &str =
    "The wallet service isn't running. Restart Raptor Lite and try again";
/// A file could not be read or written.
pub const FILE_PROBLEM: &str =
    "Couldn't read or save a wallet file. Check the folder and free disk space, then try again";
/// A send that reached too few peers (P6-R13 F1): nothing left the wallet.
pub const NOT_SENT_OFFLINE: &str =
    "Couldn't reach the network, so nothing was sent. Check your internet connection and try again";
/// Another copy of the app holds the folder (Core's own wording, which the
/// user guide quotes as a heading).
pub const ALREADY_RUNNING: &str = "Raptor Lite is already running with this wallet folder";

/// Core's first words for "a wallet already exists" (`wallet_runtime.rs`
/// create / restore). The live UI test pins them through a real Core.
const WALLET_EXISTS_CORE_TEXT: &str = "a wallet already exists";

// Import-failure sentences (P6-X127): Core's `ImportError` text is the only
// part of the input that survives into the error, and it could echo what the
// user pasted (a WIF, an address, a key), so it is never shown — each
// beginning below maps to a fixed sentence instead.
/// A pasted private key (WIF) will not read: a wrong WIF, an address pasted
/// as the key, or a WIF from another network all arrive as `WIF at line …`.
const IMPORT_WIF_BAD: &str =
    "That private key can't be read. Paste it again, complete and without changes";
/// An extended key (xpub) will not read: a dump-file `# extended …` line
/// (`extended key at line …`), or a typed xpub the key layer rejects
/// (`private key: …` / `extended-key version prefix …`, both through
/// `map_key`).
const IMPORT_EXTENDED_KEY_BAD: &str =
    "That extended key can't be read. Paste it again, complete and without changes";
/// A file the importer cannot read as a Raptoreum Core `dumpwallet` output.
const IMPORT_DUMP_FILE_BAD: &str =
    "That file can't be read as a Raptoreum Core dump. Choose the file that dumpwallet wrote";
/// P7-W3: the wallet file's own line (the dump file's twin — the wallet
/// source never reaches the text pre-checks, its file is judged by Core,
/// but the arm keeps its own sentence, not the dump's).
const IMPORT_WALLET_DAT_BAD: &str =
    "That file can't be read as a Raptoreum Core wallet file. Choose the wallet.dat Core wrote";

/// Beginnings of Core's `ImportError` text that name an extended-key (xpub)
/// fault: the dump-file `# extended …` line, plus a typed xpub that
/// `WatchOnly::from_xpub` rejects (`KeyError::PrivateKey` → `private key: …`,
/// `KeyError::VersionPrefix` → `extended-key version prefix …`). Both fold
/// through `map_key`, so a bad typed xpub arrives without a line number.
const EXTENDED_KEY_PREFIXES: &[&str] = &[
    "extended key at line ",
    "private key: not a parseable extended public key",
    "extended-key version prefix",
];
/// Beginnings that name a dump-file fault — every `ImportError` variant the
/// `import_dump` parser emits.
const DUMP_FILE_PREFIXES: &[&str] = &[
    "dump file is not",
    "malformed dump line ",
    "bad timestamp ",
    "mnemonic at line ",
    "HD seed at line ",
    "chain counter at line ",
    "address mismatch at line ",
    "script address mismatch at line ",
];

/// The import-only sentence for an `Other` error (P6-X127): the fixed line
/// for the WIF / extended-key / dump-file beginnings above, else the import
/// catch-all. Never returns the raw text (it could hold the pasted input).
fn import_sentence(m: &str) -> Cow<'static, str> {
    import_source_prefix(m).unwrap_or_else(|| {
        crate::i18n::tr("Couldn't import the wallet. Check what you entered and try again")
    })
}

/// P6-X135: the sentence an unreadable source says in its own field — the
/// SAME fixed sentence a failed import shows for that kind of source (the
/// WIF / xpub / dump branches of [`import_sentence`], by kind).
#[must_use]
pub fn unreadable_source_sentence(source: &RestoreSource) -> Cow<'static, str> {
    match source {
        RestoreSource::Wif(_) => crate::i18n::tr(IMPORT_WIF_BAD),
        RestoreSource::Xpub(_) => crate::i18n::tr(IMPORT_EXTENDED_KEY_BAD),
        RestoreSource::DumpFile(_) => crate::i18n::tr(IMPORT_DUMP_FILE_BAD),
        // P7-W3: the wallet file's own sentence — its form is this card,
        // so it stops sharing the dump file's line.
        RestoreSource::WalletDat { .. } => crate::i18n::tr(IMPORT_WALLET_DAT_BAD),
        // Words are judged by check_words on the restore screen, not here.
        RestoreSource::Mnemonic { .. } => crate::i18n::tr("Enter a valid 12 or 24 word phrase"),
    }
}

/// P6-X135: a Core refusal of the import — when it is about the SOURCE (a
/// key, an xpub, a file unreadable or not a dump), the same fixed sentence
/// goes to the source's own field; `None` stays in the form's red line.
/// No key text ever crosses this.
#[must_use]
pub fn import_source_rejection(e: &CoreError) -> Option<Cow<'static, str>> {
    match e {
        CoreError::Other(m) => import_source_prefix(m),
        CoreError::Io(m) if m.starts_with("failed to read dump file") => {
            Some(crate::i18n::tr(IMPORT_DUMP_FILE_BAD))
        }
        _ => None,
    }
}

/// The prefix check behind [`import_sentence`] and
/// [`import_source_rejection`]: which import source this message names, if
/// any.
fn import_source_prefix(m: &str) -> Option<Cow<'static, str>> {
    if m.starts_with("WIF at line ") {
        Some(crate::i18n::tr(IMPORT_WIF_BAD))
    } else if EXTENDED_KEY_PREFIXES.iter().any(|p| m.starts_with(p)) {
        Some(crate::i18n::tr(IMPORT_EXTENDED_KEY_BAD))
    } else if DUMP_FILE_PREFIXES.iter().any(|p| m.starts_with(p)) {
        Some(crate::i18n::tr(IMPORT_DUMP_FILE_BAD))
    } else {
        None
    }
}

/// P7-W3: where a Core refusal of a wallet.dat import lands — the core's
/// OWN typed sentence, shown verbatim (unlike WIF / xpub / dump, whose
/// text can echo pasted input, wallet.dat sentences name public metadata
/// only — record types, ids, method numbers — never file bytes or user
/// input, so the detail stays informative instead of a fixed line).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalletDatRefusal {
    /// The file row (not found, a folder, not a file, too large,
    /// unreadable; the BDB layer's not-a-wallet-file / in-use / not
    /// fully-written; a damaged record; not supported).
    FileRow,
    /// The file's password field (a wrong password; a locked file that
    /// was offered none).
    PasswordField,
}

/// P7-W3: the wallet file's password refusals — `wallet.dat: …`
/// sentences about the LOCK itself — and what the field says (P6-X148: in the
/// user's language, like every wrong password).
const WALLET_DAT_PASSWORD_REFUSALS: [(&str, &str); 3] = [
    (
        "wallet.dat: wrong password",
        "Wrong Raptoreum Core password",
    ),
    (
        "wallet.dat: the file is locked and a password is needed",
        "This wallet file is locked. Enter its password.",
    ),
    (
        "wallet.dat: the file has no password",
        "This wallet file has no password. Leave this field empty and choose a new password below.",
    ),
];
/// P7-W3: everything else the wallet file's import says — every
/// `Other(m)` beginning the `WalletDat` arm of `wallet_runtime.rs`
/// (the file's own check, the importer's BDB layer, the key records):
/// all of it belongs at the file row.
const WALLET_DAT_FILE_PREFIXES: &[&str] = &[
    "wallet.dat file: ",
    "wallet.dat: the file could not be found",
    "wallet.dat: the file could not be read",
    "wallet.dat: the file is larger",
    "wallet.dat: the path is a folder",
    "wallet.dat: the path isn't a file",
    "wallet.dat record of type",
    "wallet.dat carries",
    "wallet.dat master-key record",
    "wallet.dat requires features",
    "wallet.dat key record",
    "wallet.dat hdchain record",
    "wallet.dat holds no private keys",
    "wallet.dat: not enough memory",
];

/// P6-X148: a line of the import's notes in the user's language, where it is
/// a fixed sentence of Core's (the others carry counts and stay as they are).
#[must_use]
pub fn import_note(line: &str) -> Cow<'_, str> {
    const FIXED: [&str; 2] = [
        WALLET_DAT_ONE_WALLET_WARNING,
        WALLET_DAT_COPIED_OPEN_WARNING,
    ];
    match FIXED.iter().position(|fixed| *fixed == line) {
        Some(i) => crate::i18n::tr(FIXED[i]),
        None => Cow::Borrowed(line),
    }
}

/// P7-W3: a Core refusal of a wallet.dat import — the field it lands in
/// (`WalletDatRefusal`) and the sentence to show there (a file refusal: the
/// core's own);
/// `None` is not about the wallet file (the form's red line keeps it).
/// No file bytes or user input ever cross this (the sentences above are
/// the importer's typed metadata only).
#[must_use]
pub fn wallet_dat_rejection(e: &CoreError) -> Option<(WalletDatRefusal, Cow<'_, str>)> {
    let CoreError::Other(m) = e else {
        return None;
    };
    if let Some((_, text)) = WALLET_DAT_PASSWORD_REFUSALS
        .iter()
        .find(|(p, _)| m.starts_with(p))
    {
        return Some((WalletDatRefusal::PasswordField, crate::i18n::tr(text)));
    }
    if WALLET_DAT_FILE_PREFIXES.iter().any(|p| m.starts_with(p)) {
        return Some((WalletDatRefusal::FileRow, Cow::Borrowed(m)));
    }
    None
}

/// The error line for a failed create / restore / import. Logs the error
/// KIND only: these calls carry a password and words or a key, so the
/// `Display` never reaches the log.
#[must_use]
pub fn wallet_setup_failed(flow: WalletSetup, e: &CoreError) -> String {
    tracing::warn!(?flow, kind = kind(e), "wallet setup failed");
    match e {
        CoreError::Other(m) if m.starts_with(WALLET_EXISTS_CORE_TEXT) => {
            crate::i18n::tr(WALLET_EXISTS).into_owned()
        }
        // The import flow maps Core's `ImportError` beginnings to fixed
        // sentences (never the raw text); the other flows keep their
        // catch-all (P6-X127).
        CoreError::Other(m) if flow == WalletSetup::Import => import_sentence(m).into_owned(),
        // Core's password rule already speaks to the user (finding 064's
        // wording); only the trailing period goes.
        CoreError::WeakPassword(p) => {
            let s = crate::i18n::tr_dyn(&p.to_string());
            s.trim_end_matches(['.', '。']).to_owned()
        }
        CoreError::AlreadyRunning => crate::i18n::tr(ALREADY_RUNNING).into_owned(),
        CoreError::NotStarted => crate::i18n::tr(SERVICE_NOT_RUNNING).into_owned(),
        CoreError::Io(_) => crate::i18n::tr(FILE_PROBLEM).into_owned(),
        _ => match flow {
            WalletSetup::Create => crate::i18n::tr("Couldn't create the wallet. Try again"),
            WalletSetup::Restore => {
                crate::i18n::tr("Couldn't restore the wallet. Check what you entered and try again")
            }
            WalletSetup::Import => {
                crate::i18n::tr("Couldn't import the wallet. Check what you entered and try again")
            }
        }
        .into_owned(),
    }
}

/// The services screen could not read the wallet's settings (the screen
/// retries on every pump until the read lands).
#[must_use]
pub fn settings_load_failed(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "onboarding services: loading settings failed");
    crate::i18n::tr("Couldn't load your settings. Trying again")
}

/// The services screen could not save the wallet's settings.
#[must_use]
pub fn settings_save_failed(e: &CoreError) -> Cow<'static, str> {
    tracing::warn!(error = %e, "onboarding services: saving settings failed");
    crate::i18n::tr("Couldn't save your settings. Try again")
}

/// A `CoreError`'s variant name: what the secret-carrying flows log instead
/// of the error's text (which could hold the input).
#[must_use]
pub fn kind(e: &CoreError) -> &'static str {
    match e {
        CoreError::NotStarted => "NotStarted",
        CoreError::NoWallet => "NoWallet",
        CoreError::WalletNotFound(_) => "WalletNotFound",
        CoreError::WalletLocked => "WalletLocked",
        CoreError::WrongPassword => "WrongPassword",
        CoreError::NoWords => "NoWords",
        CoreError::InsufficientFunds { .. } => "InsufficientFunds",
        CoreError::BadLabel(_) => "BadLabel",
        CoreError::LabelAlreadySaved { .. } => "LabelAlreadySaved",
        CoreError::BroadcastRejected { .. } => "BroadcastRejected",
        CoreError::UnknownDraft => "UnknownDraft",
        CoreError::NotACid(_) => "NotACid",
        CoreError::Service(_) => "Service",
        CoreError::Io(_) => "Io",
        CoreError::FutureTriggerTooLong { .. } => "FutureTriggerTooLong",
        CoreError::TooManyUnused { .. } => "TooManyUnused",
        CoreError::NoElectrumServers => "NoElectrumServers",
        CoreError::WeakPassword(_) => "WeakPassword",
        CoreError::AlreadyRunning => "AlreadyRunning",
        CoreError::TxTooLarge { .. } => "TxTooLarge",
        CoreError::FeeTooLow => "FeeTooLow",
        CoreError::UniqueIdsNotHeld { .. } => "UniqueIdsNotHeld",
        CoreError::SecondFactorRequired => "SecondFactorRequired",
        CoreError::SecondFactorWrong => "SecondFactorWrong",
        CoreError::SecondFactorWait { .. } => "SecondFactorWait",
        CoreError::ClockOff => "ClockOff",
        CoreError::SpendingWindowClosed => "SpendingWindowClosed",
        CoreError::WalletFileChanged => "WalletFileChanged",
        CoreError::BackupFileExists => "BackupFileExists",
        CoreError::BackupDamaged => "BackupDamaged",
        CoreError::BackupTooNew => "BackupTooNew",
        CoreError::WalletAlreadyHere => "WalletAlreadyHere",
        CoreError::BackupOldFormat => "BackupOldFormat",
        CoreError::BackupInDataFolder => "BackupInDataFolder",
        CoreError::CollateralLocked { .. } => "CollateralLocked",
        CoreError::StillSyncing => "StillSyncing",
        CoreError::FirstScanPending => "FirstScanPending",
        CoreError::Other(_) => "Other",
    }
}

// ---------------------------------------------------------------------------
// The create-asset form (P6-AS9a; asset-create spec section 4 — every string
// verbatim; `asset_issue.rs` in rl-core holds the same refusals for the
// Core-side mapping).

/// The form's per-field errors (spec 4, "Errors").
///
/// - Use 3 to 128 characters: A-Z, 0-9, dot or underscore.
/// - This name is reserved.
/// - Enter a whole number from 1 to 21,000,000,000.
/// - Enter a number from 1 to 65535.
/// - Enter 0 to 8.
/// - The IPFS hash is too long (128 characters at most).
pub const ASSET_NAME_ERROR: &str = "Use 3 to 128 characters: A-Z, 0-9, dot or underscore.";
/// Spec 4: a reserved root name (`RTM`, `RAPTOREUM`, `WRTM`, `RTMCOIN`).
pub const ASSET_NAME_RESERVED_ERROR: &str = "This name is reserved.";
/// Spec 4: the amount-per-mint field (a whole number, 1 to 21,000,000,000).
pub const ASSET_AMOUNT_ERROR: &str = "Enter a whole number from 1 to 21,000,000,000.";
/// Spec 4: the number-of-mints field (1 to 65535).
pub const ASSET_MINTS_ERROR: &str = "Enter a number from 1 to 65535.";
/// Spec 4: the decimals field (0 to 8).
pub const ASSET_DECIMALS_ERROR: &str = "Enter 0 to 8.";
/// Spec 4: the reference-hash field (at most 128 characters).
pub const ASSET_REF_HASH_ERROR: &str = "The IPFS hash is too long (128 characters at most).";

/// Spec 4: under an imported owner address (warning style).
pub const ASSET_IMPORTED_OWNER_WARNING: &str = "This address was imported, so your recovery phrase can't restore it. Keep the private key you imported: without it, no one can mint this asset.";

/// The owner picker's `New address` button (spec 4; Q5).
pub const NEW_ADDRESS_LABEL: &str = "New address";
/// The Mint-to picker's first row, its default (spec 4; Q3).
pub const SAME_AS_OWNER: &str = "Same as owner";
/// The Mint-to picker's last row: the typed address outside this wallet
/// (spec 4; Q3).
pub const OUTSIDE_ROW_LABEL: &str = "Another wallet's address…";

/// The outside address is one no mint can pay to (Core's own sentence).
pub const ASSET_TARGET_ERROR: &str = "Enter a valid RTM address to receive the minted units.";
/// Spec 4, the name check: the name is on the local list or the explorer has
/// it, or the network just refused it. Review is off.
pub const ASSET_NAME_TAKEN: &str = "This name is taken. Checking names costs nothing.";
/// Spec 4, the name check: the explorer answered at Review.
pub const ASSET_NAME_FREE: &str = "Name looks free.";
/// Spec 4, the name check: the explorer is off, down or slow. Review stays on.
pub const ASSET_NAME_UNKNOWN: &str = "Couldn't check this name right now. The network checks it when you create, and a taken name costs nothing.";

/// P6-X101 (P6-AS9b-R F1): Core refused the create BEFORE signing — its
/// draft is stale (the wallet's coins changed while the user was
/// reviewing). Nothing was sent; the form keeps its fields.
pub const ASSET_CREATE_STALE: &str =
    "The wallet's coins changed while you were reviewing. Nothing was sent. Review again.";

/// Spec 4, the create review sheet's note.
pub const ASSET_CREATE_NOTE: &str =
    "The creation fee is not refundable. The name and decimals can never be changed.";
/// Spec 4, the create review sheet's button.
pub const ASSET_CREATE_CONFIRM: &str = "Create asset";

/// Spec 4: the fee info line's template. `{}` = the spork-22 asset fee in
/// whole RTM (both slots the same value: create and every mint each pay it).
/// The fee is known only from a `draft_asset_create` result in this tree
/// (`spork22_asset_fee_rt` is `pub(crate)` in rl-core), so the line shows
/// from the first successful draft on.
pub fn asset_fee_line(fee_rtm: u32) -> String {
    let fee = fee_rtm.to_string();
    crate::i18n::tr_args(
        "Creating costs {} RTM. Each mint costs {} RTM more. The network sets this fee. Names are first come, first served.",
        &[&fee, &fee],
    )
}

/// The inline refusal when `draft_asset_create` refuses: Core's sentence
/// (the spec-4 strings live in `rl_core::asset_issue`, which is not
/// re-exported; `CoreError::Other` carries them). P6-AS9b: a refusal with
/// its own type (the wallet is locked, its first scan is running, …) keeps
/// the words it has on the send form.
pub fn asset_draft_refusal(e: &CoreError) -> String {
    const NOT_STARTED: &str = "The wallet couldn't start the create. Nothing was sent. Try again";
    match e {
        CoreError::Other(m) if !m.is_empty() => crate::i18n::tr_dyn(m),
        CoreError::Other(_) => crate::i18n::tr(NOT_STARTED).into_owned(),
        // Its own text is about consolidating.
        CoreError::StillSyncing => crate::i18n::tr(super::asset_mint::NOT_SYNCED).into_owned(),
        typed => super::send::confirm_own_words(typed)
            .unwrap_or_else(|| crate::i18n::tr(NOT_STARTED).into_owned()),
    }
}

// ---------------------------------------------------------------------------
// row menu (P6-X132)

/// The right-click row menu's greyed "Copy address" second line: the row's
/// tx pays several addresses that are not ours — there is no single one to
/// copy (the owner's words, 11-30).
pub const CANNOT_COPY_MULTIPLE_OUTPUTS: &str = "Cannot copy due to multiple outputs";
/// The right-click row menu's greyed "Copy address" second line: the row's
/// tx landed on several of our addresses — there is no single one to copy
/// (the owner's words, 11-30).
pub const CANNOT_COPY_MULTIPLE_ADDRESSES: &str = "Cannot copy due to multiple addresses";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::assets::{parse_asset_amount_to_base, parse_unique_selection};
    use crate::vm::send::uri;
    use crate::vm::send::{parse_duration_field, parse_fiat_units, parse_rtm_to_sats};

    /// A valid regtest / mainnet address (the vm/send.rs fixtures).
    const REGTEST_ADDR: &str = "yM9DkiJ1tKexyy6rEBjm3jbg4pLbpkRNKe";
    const MAINNET_ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

    /// Text a library error carries (the old lines' shapes).
    const LIBRARY_TEXT: [&str; 12] = [
        "invalid value",
        "bech32",
        "base58",
        "separator",
        "service error",
        "i/o error",
        "decode",
        "(v0",
        "data dir",
        "failed",
        "uri",
        "is now",
    ];

    /// The finding's rules for one shown sentence: no `:`-joined fragment
    /// (the `format!("…: {e}")` shape), no library text, none of the user's
    /// `input`, no quotes, sentence case, no trailing period.
    fn assert_plain(m: &str, input: &str) {
        assert!(!m.is_empty(), "an empty message");
        assert!(!m.contains(':'), "a ':'-joined fragment in {m:?}");
        let lower = m.to_lowercase();
        for lib in LIBRARY_TEXT {
            assert!(!lower.contains(lib), "library text {lib:?} in {m:?}");
        }
        if !input.is_empty() {
            assert!(!m.contains(input), "the input {input:?} is echoed in {m:?}");
        }
        assert!(!m.contains('"'), "quotes in {m:?}");
        assert!(
            m.chars().next().is_some_and(char::is_uppercase),
            "sentence case: {m:?}"
        );
        assert!(!m.ends_with('.'), "a trailing period on {m:?}");
    }

    // ── addresses ──────────────────────────────────────────────────────────

    #[test]
    fn address_invalid() {
        for input in [
            "x",
            "not-an-address-qq",
            "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubv",
        ] {
            let m = address_error(input, &Params::REGTEST).expect("refused");
            assert_eq!(m, "That isn't a Raptoreum address. Check it and try again");
            assert_plain(m, if input.len() > 1 { input } else { "" });
        }
        assert_eq!(address_error(REGTEST_ADDR, &Params::REGTEST), None);
    }

    #[test]
    fn address_other_network() {
        let m = address_error(MAINNET_ADDR, &Params::REGTEST).expect("refused");
        assert_eq!(
            m,
            "That address is for a different Raptoreum network. Check it and try again"
        );
        assert_plain(m, MAINNET_ADDR);
        let m = address_error(REGTEST_ADDR, &Params::MAINNET).expect("refused");
        assert_eq!(m, ADDRESS_OTHER_NETWORK);
        assert_eq!(address_error(MAINNET_ADDR, &Params::MAINNET), None);
    }

    // ── payment links (through the link parser) ────────────────────────────

    fn link_err(link: &str) -> String {
        uri::parse(link, &Params::REGTEST).expect_err("refused")
    }

    #[test]
    fn link_not_a_link() {
        let m = link_err("bitcoin:abc");
        assert_eq!(m, "This isn't a Raptoreum payment link");
        assert_plain(&m, "bitcoin");
    }

    #[test]
    fn link_no_address() {
        let m = link_err("raptoreum:?amount=1");
        assert_eq!(m, "This payment link has no address");
        assert_plain(&m, "");
    }

    #[test]
    fn link_address_invalid() {
        let m = link_err("raptoreum:notanaddress?amount=1");
        assert_eq!(m, "This payment link has an invalid address");
        assert_plain(&m, "notanaddress");
    }

    #[test]
    fn link_address_other_network() {
        let m = link_err(&format!("raptoreum:{MAINNET_ADDR}"));
        assert_eq!(m, "This payment link is for a different Raptoreum network");
        assert_plain(&m, MAINNET_ADDR);
    }

    #[test]
    fn link_unknown_requirement() {
        for q in ["req-zzfoo=1", "req-zzfoo"] {
            let m = link_err(&format!("raptoreum:{REGTEST_ADDR}?{q}"));
            assert_eq!(
                m,
                "This payment link asks for something this wallet doesn't support"
            );
            assert_plain(&m, "zzfoo");
        }
    }

    #[test]
    fn link_amount_repeated() {
        let m = link_err(&format!("raptoreum:{REGTEST_ADDR}?amount=1&amount=2"));
        assert_eq!(m, "This payment link has more than one amount");
        assert_plain(&m, "");
    }

    #[test]
    fn link_amount_invalid() {
        for amt in ["1,5", "abc7", "1.123456789"] {
            let m = link_err(&format!("raptoreum:{REGTEST_ADDR}?amount={amt}"));
            assert_eq!(m, "This payment link has an invalid amount");
            assert_plain(&m, amt);
        }
    }

    #[test]
    fn link_amount_zero() {
        let m = link_err(&format!("raptoreum:{REGTEST_ADDR}?amount=0.0"));
        assert_eq!(m, "This payment link asks for an amount of zero");
        assert_plain(&m, "0.0");
    }

    // ── amounts (through the parsers: what they accept is unchanged) ───────

    #[test]
    fn amount_empty() {
        for input in ["", " ", "."] {
            let m = parse_rtm_to_sats(input).expect_err("refused");
            assert_eq!(m, "Enter an amount");
            assert_plain(&m, "");
            assert_eq!(parse_fiat_units(input).expect_err("refused"), m);
        }
    }

    #[test]
    fn amount_not_a_number() {
        for input in ["1,5", "abc", "-1", "1.2.3", "+2"] {
            let m = parse_rtm_to_sats(input).expect_err("refused");
            assert_eq!(m, "Enter a number like 1.5");
            assert_plain(&m, input);
            assert_eq!(parse_fiat_units(input).expect_err("refused"), m);
            assert_eq!(
                parse_asset_amount_to_base(input, 2).expect_err("refused"),
                m
            );
        }
    }

    #[test]
    fn amount_too_many_decimals() {
        let m = parse_rtm_to_sats("1.123456789").expect_err("refused");
        assert_eq!(m, "Use at most 8 decimal places");
        assert_plain(&m, "1.123456789");
        assert_eq!(parse_fiat_units("1.123456789").expect_err("refused"), m);
        // An asset's own decimals.
        let cases = [
            (0, "1.5", "Enter a whole number"),
            (1, "1.55", "Use at most 1 decimal place"),
            (4, "1.55555", "Use at most 4 decimal places"),
        ];
        for (d, input, want) in cases {
            let m = parse_asset_amount_to_base(input, d).expect_err("refused");
            assert_eq!(m, want, "{d} decimals");
            assert_plain(&m, input);
        }
    }

    #[test]
    fn amount_too_large() {
        let big = "184467440737.09551616"; // u64::MAX sats + 1
        let m = parse_rtm_to_sats(big).expect_err("refused");
        assert_eq!(m, "Amount is too large");
        assert_plain(&m, big);
        let huge = "999999999999999999999999999999999999999";
        assert_eq!(parse_rtm_to_sats(huge).expect_err("refused"), m);
        assert_eq!(parse_asset_amount_to_base(huge, 8).expect_err("refused"), m);
    }

    #[test]
    fn amounts_accepted_stay_accepted() {
        // Only the wording changed (P6-V29a); P6-V30 unified the parsers.
        assert_eq!(parse_rtm_to_sats("5."), Ok(500_000_000));
        assert_eq!(parse_rtm_to_sats("0.00000001"), Ok(1));
        assert_eq!(parse_rtm_to_sats("184467440737.09551615"), Ok(u64::MAX));
        assert_eq!(parse_asset_amount_to_base("12.5", 2), Ok(1_250_000_000));
        // P6-V30 decided ".5": half a coin, in every amount box (it was
        // refused as not a number).
        assert_eq!(parse_rtm_to_sats(".5"), Ok(50_000_000));
        assert_eq!(parse_fiat_units(".5"), Ok(50_000_000));
        assert_eq!(parse_asset_amount_to_base(".5", 2), Ok(50_000_000));
    }

    /// P6-V30 (finding 068 item 1): one amount rule. Send in RTM, Send in
    /// fiat and the asset Send form (8 decimals) read every string the same
    /// way; rl-cli's `amount_rule_matches_the_gui` runs the same table
    /// through `--amount`. ".5" is accepted everywhere.
    #[test]
    fn one_amount_rule_for_every_entry_point() {
        use AmountProblem::{Empty, NotANumber, TooLarge, TooManyDecimals};
        // `Ok` = value × 10^8 (sats for RTM; base units for an asset).
        let rows: [(&str, Result<u128, AmountProblem>); 12] = [
            ("1", Ok(100_000_000)),
            ("1.", Ok(100_000_000)),
            (".5", Ok(50_000_000)),
            ("0.123456789", Err(TooManyDecimals(8))),
            ("1,5", Err(NotANumber)),
            (" 1 ", Ok(100_000_000)),
            ("1e3", Err(NotANumber)),
            ("-1", Err(NotANumber)),
            ("+1", Err(NotANumber)),
            ("", Err(Empty)),
            (".", Err(Empty)),
            // The largest amount every entry point holds (an asset amount
            // is an i64).
            ("92233720368.54775807", Ok(i64::MAX as u128)),
        ];
        let mut wrong = Vec::new();
        for (input, want) in rows {
            let want = want.map_err(AmountProblem::message);
            let got = [
                ("send", parse_rtm_to_sats(input).map(u128::from)),
                ("fiat", parse_fiat_units(input)),
                (
                    "asset",
                    parse_asset_amount_to_base(input, 8).map(|v| v.unsigned_abs().into()),
                ),
            ];
            for (entry, got) in got {
                if got != want {
                    wrong.push(format!("{entry} {input:?}: got {got:?}, want {want:?}"));
                }
            }
        }
        // Past each type's top: "too large", never a wrapped number.
        let too_large = TooLarge.message();
        if parse_rtm_to_sats("184467440737.09551616") != Err(too_large.clone()) {
            wrong.push("send: u64::MAX + 1 sat".to_owned());
        }
        if parse_asset_amount_to_base("92233720368.54775808", 8) != Err(too_large) {
            wrong.push("asset: i64::MAX + 1".to_owned());
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn number_too_large() {
        let m = parse_duration_field("99999999999").expect_err("refused");
        assert_eq!(m, "Number is too large");
        assert_plain(&m, "99999999999");
        assert_eq!(parse_duration_field("2147483648").expect_err("refused"), m);
    }

    #[test]
    fn unique_id_kinds() {
        let held = [0u64, 100];
        let cases = [
            ("x5", "Use IDs like 5 or 7-9"),
            ("99999999999999999999999", "An ID is too large"),
            ("9-7", "Write each range low to high, like 7-9"),
        ];
        for (input, want) in cases {
            let m = parse_unique_selection(input, &held).expect_err("refused");
            assert_eq!(m, want, "{input}");
            assert_plain(&m, input);
        }
    }

    // ── assets: verify and preview ─────────────────────────────────────────

    #[test]
    fn asset_not_verified_names_no_source() {
        for source in [MetaSource::Unverified, MetaSource::Raw] {
            let m = asset_not_verified(source);
            assert_eq!(
                m,
                "The server could not verify this asset. Sending stays off until it is verified"
            );
            assert_plain(&m, source.as_str());
        }
    }

    #[test]
    fn asset_verify_failed_kinds() {
        let m = asset_verify_failed(&CoreError::NoElectrumServers);
        assert_eq!(
            m,
            "No Electrum server is set. Add one in Settings, then try again"
        );
        assert_plain(&m, "");
        for e in [
            CoreError::Service("connection refused zz".into()),
            CoreError::Io("disk zz".into()),
            CoreError::Other("command thread died zz".into()),
        ] {
            let m = asset_verify_failed(&e);
            assert_eq!(
                m,
                "The asset couldn't be verified right now. Try again later"
            );
            assert_plain(&m, "zz");
        }
    }

    #[test]
    fn preview_failed_kinds() {
        for e in [
            CoreError::Service("image too large zz".into()),
            CoreError::Io("gateway timeout zz".into()),
            CoreError::Other("command thread died zz".into()),
        ] {
            let m = preview_failed(&e);
            assert_eq!(m, "The preview couldn't be loaded. Try again later");
            assert_plain(&m, "zz");
        }
    }

    #[test]
    fn preview_not_an_image_kind() {
        let m = preview_not_an_image(&"The image format could not be determined zz");
        assert_eq!(m, "This preview isn't an image the wallet can show");
        assert_plain(&m, "zz");
    }

    #[test]
    fn previews_not_turned_on_kind() {
        let m = previews_not_turned_on(&CoreError::Io("read-only zz".into()));
        assert_eq!(m, "Couldn't turn on previews. Try again");
        assert_plain(&m, "zz");
    }

    #[test]
    fn gateway_unknown_reads_inside_the_consent_sentence() {
        let g = gateway_unknown(&CoreError::Io("settings zz".into()));
        assert_eq!(g, "your IPFS gateway");
        let sentence = format!("Load the preview from {g}");
        assert_plain(&sentence, "zz");
    }

    // ── onboarding ─────────────────────────────────────────────────────────

    const PW: &str = "Kp4!zW9#mQ2x";
    const WORDS: &str = "abandon ability able about";

    #[test]
    fn wallet_exists() {
        let e = CoreError::Other(
            "a wallet already exists in this data directory (v0: one wallet per data dir)".into(),
        );
        for flow in [
            WalletSetup::Create,
            WalletSetup::Restore,
            WalletSetup::Import,
        ] {
            let m = wallet_setup_failed(flow, &e);
            assert_eq!(
                m,
                "A wallet already exists in this folder. Restart Raptor Lite to open it"
            );
            assert_plain(&m, "");
        }
    }

    #[test]
    fn wallet_setup_catch_all_per_flow() {
        // The raw text could hold the input (words, a WIF, a password): it is
        // never shown, and `kind` (what is logged) never carries it either.
        let e = CoreError::Other(format!("bad input near {WORDS} / {PW}"));
        let cases = [
            (WalletSetup::Create, "Couldn't create the wallet. Try again"),
            (
                WalletSetup::Restore,
                "Couldn't restore the wallet. Check what you entered and try again",
            ),
            (
                WalletSetup::Import,
                "Couldn't import the wallet. Check what you entered and try again",
            ),
        ];
        for (flow, want) in cases {
            let m = wallet_setup_failed(flow, &e);
            assert_eq!(m, want);
            assert_plain(&m, WORDS);
            assert_plain(&m, PW);
        }
        assert_eq!(kind(&e), "Other");
        assert_eq!(kind(&CoreError::Service(PW.into())), "Service");
    }

    #[test]
    fn import_setup_sentences_by_beginning() {
        // P6-X127: the raw `Other` text could hold the pasted input, so the
        // Import flow shows a fixed sentence per beginning and never the raw
        // text. Only the Import flow maps these — Create/Restore keep their
        // own catch-all.
        const WIF_BAD: &str =
            "That private key can't be read. Paste it again, complete and without changes";
        const EXT_BAD: &str =
            "That extended key can't be read. Paste it again, complete and without changes";
        const DUMP_BAD: &str = "That file can't be read as a Raptoreum Core dump. Choose the file that dumpwallet wrote";

        // A wrong WIF, a pasted address, and a wrong-network WIF all arrive
        // through the WIF path as `WIF at line …`.
        for wif in [
            "WIF at line 0: bad base58 character",
            "WIF at line 0: WIF payload is 24 bytes; expected 33 (uncompressed) or 34 ending in \
             0x01 (compressed)",
            "WIF at line 0: WIF prefix 0x80 != regtest WIF prefix 0xef",
        ] {
            let e = CoreError::Other(wif.into());
            let m = wallet_setup_failed(WalletSetup::Import, &e);
            assert_eq!(m, WIF_BAD);
            assert_plain(&m, wif);
        }
        // An extended key: a dump-file `# extended …` line, or a typed xpub
        // the key layer rejects (no line number).
        for ext in [
            "extended key at line 3: invalid base58 character",
            "private key: not a parseable extended public key (xpub/tpub)",
            "extended-key version prefix does not match chain 'regtest' (got Main, want RegTest)",
        ] {
            let e = CoreError::Other(ext.into());
            let m = wallet_setup_failed(WalletSetup::Import, &e);
            assert_eq!(m, EXT_BAD);
            assert_plain(&m, ext);
        }
        // Every dump-file fault → the dump sentence.
        for dump in [
            "dump file is not valid UTF-8 (first invalid byte at offset 10)",
            "malformed dump line 4: unexpected line",
            "bad timestamp \"2026-13-99\" at line 2: bad month",
            "mnemonic at line 1: bad word count",
            "HD seed at line 1: seed is 64 bits; BIP32 allows 128–512",
            "chain counter at line 2: not an integer",
            "address mismatch at line 5: WIF address != `# addr=` value",
            "script address mismatch at line 6: P2SH address != `# addr=` value",
        ] {
            let e = CoreError::Other(dump.into());
            let m = wallet_setup_failed(WalletSetup::Import, &e);
            assert_eq!(m, DUMP_BAD);
            assert_plain(&m, dump);
        }
        // Unrecognised text keeps the import catch-all (never the raw text).
        let other = CoreError::Other(format!("bad input near {WORDS} / {PW}"));
        assert_eq!(
            wallet_setup_failed(WalletSetup::Import, &other),
            "Couldn't import the wallet. Check what you entered and try again"
        );
        // The mapping is Import-only: the same beginning in another flow is
        // that flow's own catch-all.
        let wif = CoreError::Other("WIF at line 0: bad base58 character".into());
        assert_eq!(
            wallet_setup_failed(WalletSetup::Create, &wif),
            "Couldn't create the wallet. Try again"
        );
        assert_eq!(
            wallet_setup_failed(WalletSetup::Restore, &wif),
            "Couldn't restore the wallet. Check what you entered and try again"
        );
    }

    #[test]
    fn wallet_setup_typed_kinds() {
        let cases = [
            (
                CoreError::NotStarted,
                "The wallet service isn't running. Restart Raptor Lite and try again",
            ),
            (
                CoreError::Io(format!("open {PW}")),
                "Couldn't read or save a wallet file. Check the folder and free disk space, then try again",
            ),
            (
                CoreError::AlreadyRunning,
                "Raptor Lite is already running with this wallet folder",
            ),
            (
                CoreError::WeakPassword(rl_core::api::PasswordProblem::TooShort),
                "The password needs at least 12 characters",
            ),
        ];
        for (e, want) in cases {
            for flow in [
                WalletSetup::Create,
                WalletSetup::Restore,
                WalletSetup::Import,
            ] {
                let m = wallet_setup_failed(flow, &e);
                assert_eq!(m, want, "{flow:?} {}", kind(&e));
                assert_plain(&m, PW);
            }
        }
    }

    #[test]
    fn settings_load_and_save() {
        let e = CoreError::Io("store corrupt zz".into());
        let m = settings_load_failed(&e);
        assert_eq!(m, "Couldn't load your settings. Trying again");
        assert_plain(&m, "zz");
        let m = settings_save_failed(&e);
        assert_eq!(m, "Couldn't save your settings. Try again");
        assert_plain(&m, "zz");
    }
}

//! Transaction detail screen (P5-B1-3, PLAN §7.2): amounts, fee breakdown,
//! status word ("Unconfirmed n/6" → "Confirmed", P6-BADGE-2), inputs/outputs,
//! label and explorer links.
//!
//! P6-M9 (FINDINGS M9/M12): every row with an address carries the full
//! address for its copy icon; a foreign input shows the address its P2PKH
//! scriptSig names (rl-core derives it) without an amount.
//!
//! P6-V13: repeated amount-less input addresses share one row ("×N inputs",
//! finding 017); the fee card shows only when the fee is known (finding 018,
//! reverses P6-M9's "Paid by the sender"); the txid and the addresses are
//! explorer links, on by default, with a one-time notice at the first click
//! and a shell-free browser launch (finding 019).
//!
//! The VM holds the selected txid plus the `Core::tx_detail` result (and the
//! latest tip for the status word) and renders it into the `TxDetail` global
//! via [`sync_to_global`]. Formatting is unit-tested here; no logic lives in
//! `ui/screens/tx-detail.slint` (PLAN §7 rule 1).

use crate::clipboard::{Clipboard, ClipboardError};
use crate::vm::{format, home, router::Screen};
use crate::{App, BadgeStatus, ScriptRow, TxDetail as TxDetailGlobal};
use rl_core::api::{AssetBalance, FutureLock, IssueKind, RewardTag, ScriptView, TxSummary};
use rl_core::{Address, Chain, Params, Txid};
use slint::ComponentHandle;
use slint::ModelRc;
use slint::SharedString;
use slint::VecModel;

/// The documented Raptoreum explorer base (the public mainnet endpoint —
/// `rl_core::asset_meta` rung 3; there is no public regtest explorer).
pub const MAINNET_EXPLORER_BASE: &str = "https://explorer.raptoreum.com";

/// One script side of the detail (an input or output), formatted for display.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptRowView {
    /// The display address, or what the script is when it has none
    /// ([`script_label`]: "Unknown script", "Data (OP_RETURN)", "Empty
    /// script" — P5-B1-F2 finding 4).
    pub address: String,
    /// P6-M9: the FULL display address the row's copy icon copies — ""
    /// when the script has no address (the icon hides).
    pub copy_address: String,
    /// The formatted value; "" for an address with no known value (a
    /// foreign input: a light wallet has no previous output, P6-M9); "—"
    /// when the side has neither.
    pub value: String,
    /// Whether this wallet is the (known) holder of the script.
    pub ours: bool,
    /// The asset reference (short id, with the unique index when unique) or
    /// "" for RTM.
    pub asset: String,
    /// P6-V13 (finding 017): how many inputs share this row (1 = one input;
    /// above 1 the value reads "×N inputs"). Outputs are always 1.
    pub count: u32,
}

/// The formatted view of the screen. Empty strings / empty lists hide their
/// elements in the slint screen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DetailView {
    /// A detail exists for the selected txid (`false` = "not found").
    pub found: bool,
    /// A `Core::tx_detail` fetch is in flight.
    pub loading: bool,
    /// The displayed txid (hex, natural order) — "" when none selected.
    pub txid: String,
    /// The txid middle-truncated for display (the txid row): first 8 + "…"
    /// + last 8 of the full hex above. Copy hands over the FULL hex.
    pub txid_short: String,
    /// The status badge colour variant ([`format::status_badge`]).
    pub badge: BadgeStatus,
    /// The full status word ("Unconfirmed 0/6", "Unconfirmed 1/6", "Confirmed")
    /// — the same mapping as Activity/Home (P6-BADGE-2 item 3); the count is
    /// folded in, so there is no separate "n of 6" line.
    pub badge_label: String,
    /// A verified InstantSend lock: the badge shows the lock icon.
    pub instant_locked: bool,
    /// The net amount ("+0.5 RTM" / "-0.4 RTM").
    pub amount: String,
    /// The absolute time of the tx in local time with its zone named for
    /// that instant ("Jan 12, 2026, 14:30 EST"; "… UTC+4" for a numeric
    /// zone name — `format::absolute_time`, P6-V30b/V30c) or "—".
    pub time: String,
    /// The miner fee (P6-V13, finding 018): the formatted fee when rl-core
    /// knows it (every input is the wallet's own) and it is above zero; ""
    /// otherwise (an incoming payment, or a send with a foreign input) —
    /// the row hides.
    pub miner_fee: String,
    /// The special-fee line (futures/assets, "" = none).
    pub special_fee: String,
    /// The fee card shows (finding 018): a known miner fee or a special fee.
    pub has_fee: bool,
    /// The user label ("" = none; read-only here, P5-B2-2 adds editing).
    pub label: String,
    /// The kind line (P6-AS8, asset-create spec §4): an issue tx's words —
    /// "Created asset {name}" / "Minted {amount} {name}" (the amount at the
    /// asset's decimals, from the tx's asset transfer) — "" for every other
    /// tx (the row hides).
    pub kind: String,
    /// The input rows ([`input_rows`]: repeated amount-less addresses share
    /// a row).
    pub inputs: Vec<ScriptRowView>,
    /// The inputs heading with the total count ("Inputs (11)"), so the
    /// number stays visible after grouping (finding 017).
    pub inputs_title: String,
    /// The output rows.
    pub outputs: Vec<ScriptRowView>,
    /// The txid and the addresses render as explorer links (finding 019):
    /// the setting is on and the network has a public explorer (mainnet).
    pub explorer_links: bool,
    /// The one-time explorer notice is up (a link was clicked before the
    /// notice was ever accepted; Open or Cancel closes it).
    pub notice_open: bool,
    /// P6-X76b: the future badge's words ("Future locked" / "Future
    /// unlocked"); "" = not a future.
    pub future_label: String,
    /// P6-X76b: the future is still locked (the closed padlock).
    pub future_locked: bool,
    /// P6-X76b: the time left while locked ("unlocks in ~9 blocks (~18
    /// min)" / "unlocks 10 blocks after confirmation" / "Spendable" once a
    /// mature incoming coin unlocks); "" otherwise.
    pub future_text: String,
    /// P6-X76b item 2 (review C2): the detail's second info line, joined by
    /// the VM — `"Confirmations: N · Block height: 1,458,817"` (both
    /// present while the tip is known and the tx is in a block),
    /// `"Block height: N"` alone while the tip is unknown, `""` for an
    /// unconfirmed tx (the line hides).
    pub block_info: String,
}

/// The tx's label edit (P5-B2-2 decision 1): the address being labelled —
/// the tx's label address (P5-FX-018: a sent tx's payee output, a received
/// tx's receiving output — [`TxDetailVm::address`]) — and the name currently
/// in
/// the edit field. `None` = not editing (the label renders read-only, as
/// P5-B1-3 shipped). The save goes through `Core::set_label` (P5-C1-1); the
/// the app VM issues it and applies the result (`AppVm::apply_tx_label`,
/// src/vm/mod.rs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelDraft {
    /// The address the edit labels (the payee, or our receiving output).
    pub address: Address,
    /// The name currently typed ("" clears the label on save).
    pub name: String,
}

/// The screen VM (P5-B1-3): the selected txid, the `Core::tx_detail` result,
/// the latest tip and the gui.toml settings the screen reads.
pub struct TxDetailVm {
    /// The route this screen occupies.
    _screen: Screen,
    /// The selected txid (None = the screen is not open on anything).
    txid: Option<Txid>,
    /// The detail result (None = unknown txid → "not found").
    detail: Option<rl_core::api::TxDetail>,
    /// A fetch is in flight (between [`Self::open`] and [`Self::apply`]).
    loading: bool,
    /// The latest tip height — the reference for the status word.
    tip_height: Option<u32>,
    /// gui.toml `explorer_links` (finding 019: default on).
    explorer_links: bool,
    /// gui.toml `explorer_notice_seen`: the one-time notice was accepted
    /// (Open) once — later clicks open at once.
    notice_seen: bool,
    /// The link the open notice is holding (`Some` = the notice is up).
    pending: Option<ExplorerTarget>,
    /// The browser launcher ([`spawn_browser`] in production; the UI tests
    /// put a recorder here — [`Self::set_opener`]).
    opener: Box<BrowserOpener>,
    /// The wallet's chain — address display params and the explorer base.
    network: Chain,
    /// The label edit (P5-B2-2 decision 1) — `None` = the label renders
    /// read-only (P5-B1-3's shape).
    label_draft: Option<LabelDraft>,
    /// P6-X76b: the futures locks (`Core::futures`) — the shown tx, when it
    /// is a future, carries its lock badge.
    futures: Vec<FutureLock>,
    /// P6-AS8: the held assets (`Core::asset_balances`, the same list the
    /// activity screen gets) — a mint row's kind line resolves the minted
    /// asset's name + decimals from it.
    assets: Vec<AssetBalance>,
}

/// The browser launcher's shape (a [`BrowserCommand`] in, the spawn result
/// out).
pub type BrowserOpener = dyn FnMut(&BrowserCommand) -> std::io::Result<()>;

impl Default for TxDetailVm {
    fn default() -> Self {
        Self {
            _screen: Screen::TxDetail,
            txid: None,
            detail: None,
            loading: false,
            tip_height: None,
            // Finding 019 (the owner, 11-22): on by default, with the notice.
            explorer_links: true,
            notice_seen: false,
            pending: None,
            opener: Box::new(spawn_browser),
            // Matches the gui.toml default (a gui.toml-less node is mainnet).
            network: Chain::Mainnet,
            label_draft: None,
            futures: Vec::new(),
            assets: Vec::new(),
        }
    }
}

/// What a click on an explorer link did ([`TxDetailVm::request_explorer`],
/// [`TxDetailVm::confirm_notice`]).
#[derive(Debug)]
pub enum ExplorerOutcome {
    /// Nothing: links are off, the network has no explorer, or the target is
    /// not part of the shown transaction.
    Ignored,
    /// The one-time notice went up (nothing opened yet).
    NoticeShown,
    /// The browser was started.
    Opened,
    /// The launch failed or the URL was refused (the app VM toasts it).
    Failed(std::io::Error),
}

/// The fee breakdown (P5-B1-3): the miner-fee line and the special-fee line
/// (futures/assets, whole RTM → satoshi). Zero or unknown fees render ""
/// (the screen hides them).
#[must_use]
pub fn fee_breakdown(miner: Option<u64>, special: Option<u64>) -> (String, String) {
    let miner = miner
        .filter(|&f| f > 0)
        .map(format::amount_string)
        .unwrap_or_default();
    let special = special
        .filter(|&f| f > 0)
        .map(format::amount_string)
        .unwrap_or_default();
    (miner, special)
}

/// The txid row's display form (P6-UI2b): middle-truncated — the first 8
/// and last 8 characters, the dropped middle behind "…" ("8f091a2d…14e4ba6e").
/// A hex id has no word boundaries of interest and is ASCII, so byte slices
/// are safe; an id of 16 chars or fewer passes through whole (truncating it
/// would hide more than it keeps).
#[must_use]
pub fn short_id(hex: &str) -> String {
    if hex.len() > 16 {
        format!("{}…{}", &hex[..8], &hex[hex.len() - 8..])
    } else {
        hex.to_owned()
    }
}

/// One script side of the detail, formatted (an address-less script renders
/// what it is via [`script_label`]). P6-M9: an address with no known value
/// — a foreign input, whose address rl-core reads from its P2PKH scriptSig
/// — shows no amount (""); a side with neither keeps "—". The full address
/// rides along for the row's copy icon.
#[must_use]
pub fn script_row(view: &ScriptView, network: Chain) -> ScriptRowView {
    let address = view
        .address
        .as_ref()
        .map(|a| a.display(params_for(network)));
    let value = match (view.value_sats, &address) {
        (Some(v), _) => format::amount_string(v),
        (None, Some(_)) => String::new(),
        (None, None) => "—".to_owned(),
    };
    ScriptRowView {
        address: address
            .clone()
            .unwrap_or_else(|| script_label(&view.script)),
        copy_address: address.unwrap_or_default(),
        value,
        ours: view.is_ours,
        asset: view
            .asset
            .as_ref()
            .map(|t| {
                if t.is_unique {
                    format!("{} #{}", t.asset_id, t.unique_id.unwrap_or(0))
                } else {
                    t.asset_id.clone()
                }
            })
            .unwrap_or_default(),
        count: 1,
    }
}

/// The label for a script that has no decoded address (P5-B1-F2 finding 4):
/// an OP_RETURN output (`script[0] == 0x6a` — Core's `OP_RETURN = 0x6a`,
/// src/script/script.h:84) is data; P6-M9: an empty script is empty (only a
/// script the wallet cannot read is "Unknown script"). A bare "—" reads as
/// a missing value, so the row shows what it is.
#[must_use]
pub fn script_label(script: &[u8]) -> String {
    match script.first() {
        None => crate::i18n::tr("Empty script").into_owned(),
        Some(&0x6a) => crate::i18n::tr("Data (OP_RETURN)").into_owned(),
        Some(_) => crate::i18n::tr("Unknown script").into_owned(),
    }
}

/// The params for the wallet's chain (address display forms).
#[must_use]
pub fn params_for(network: Chain) -> &'static Params {
    match network {
        Chain::Mainnet => &Params::MAINNET,
        Chain::Regtest => &Params::REGTEST,
    }
}

/// The explorer URL of a transaction (P5-B1-3 decision 2; finding 019: the
/// explorer's path is `/transaction/<txid>`): only the mainnet has a public
/// explorer, so regtest returns "" (no link).
#[must_use]
pub fn explorer_tx_url(network: Chain, txid: &Txid) -> String {
    match network {
        Chain::Mainnet => format!("{MAINNET_EXPLORER_BASE}/transaction/{txid}"),
        Chain::Regtest => String::new(),
    }
}

/// The explorer URL of an address (finding 019: `/address/<address>`, the
/// mainnet display form); regtest returns "".
#[must_use]
pub fn explorer_address_url(network: Chain, address: &Address) -> String {
    match network {
        Chain::Mainnet => format!(
            "{MAINNET_EXPLORER_BASE}/address/{}",
            address.display(&Params::MAINNET)
        ),
        Chain::Regtest => String::new(),
    }
}

/// What an explorer link opens (finding 019 split b): typed values only, so
/// no caller can hand the browser text from a peer, a label or a URI — the
/// URL is built here from a [`Txid`] or an [`Address`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExplorerTarget {
    /// A transaction (`/transaction/<txid>`).
    Tx(Txid),
    /// An address (`/address/<address>`).
    Address(Address),
}

impl ExplorerTarget {
    /// The target's URL on `network` ("" on regtest: no public explorer).
    #[must_use]
    pub fn url(&self, network: Chain) -> String {
        match self {
            ExplorerTarget::Tx(t) => explorer_tx_url(network, t),
            ExplorerTarget::Address(a) => explorer_address_url(network, a),
        }
    }
}

/// The platform whose browser launcher [`browser_command`] builds (a value,
/// so every platform's command is unit-testable on any host).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    /// Windows: `explorer.exe <url>`, so the Windows shell opens the URL with
    /// the user's default browser (P6-X75; no command shell).
    Windows,
    /// macOS: `open`.
    MacOs,
    /// Linux and the rest: `xdg-open`.
    Other,
}

impl Platform {
    /// The platform this binary was built for.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else {
            Platform::Other
        }
    }
}

/// A browser launch: the program and its arguments, passed straight to the
/// OS (no shell ever parses them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserCommand {
    /// The program to run.
    pub program: String,
    /// Its arguments (the URL is the last one).
    pub args: Vec<String>,
}

/// Why a URL was refused before any process started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedUrl(pub String);

impl std::fmt::Display for RefusedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            crate::i18n::tr_args(
                "refused a link outside the explorer: {}",
                &[self.0.as_str()]
            )
        )
    }
}

/// The base58 alphabet an address's display form is drawn from (no `0`,
/// `O`, `I` or `l`).
const BASE58_ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

/// Whether `url` is an explorer link this app builds (P6-X75): the https
/// explorer base + `/transaction/` + a [`Txid`]'s display form (exactly 64
/// lowercase hex characters), or + `/address/` + an address's display form
/// (26 to 35 base58 characters).
fn explorer_link_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(MAINNET_EXPLORER_BASE) else {
        return false;
    };
    if let Some(id) = rest.strip_prefix("/transaction/") {
        id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    } else if let Some(id) = rest.strip_prefix("/address/") {
        (26..=35).contains(&id.len()) && id.bytes().all(|b| BASE58_ALPHABET.contains(&b))
    } else {
        false
    }
}

/// The browser command for `url` on `platform` (finding 019 split b). The
/// URL must pass `explorer_link_ok` (a txid's 64 hex characters or an
/// address's base58 characters after the https explorer base), so nothing a
/// shell could read as syntax can ever get through; anything else is
/// refused. Windows (P6-X75, the owner, 11-27: the old `rundll32` URL handler
/// opened Edge on Windows 11 with Firefox as the default) runs
/// `<system_root>\explorer.exe` (the full path: no PATH search) with the URL
/// as its only argument: the Windows shell opens an https URL with the
/// user's default browser (Settings > Default apps), and no browser is
/// named here. No `cmd.exe`, so `&`, `|`, `^` and `%` are never parsed.
pub fn browser_command(
    platform: Platform,
    url: &str,
    system_root: &str,
) -> Result<BrowserCommand, RefusedUrl> {
    if !explorer_link_ok(url) {
        return Err(RefusedUrl(url.to_owned()));
    }
    let url = url.to_owned();
    Ok(match platform {
        Platform::Windows => BrowserCommand {
            program: format!("{}\\explorer.exe", system_root.trim_end_matches('\\')),
            args: vec![url],
        },
        Platform::MacOs => BrowserCommand {
            program: "open".to_owned(),
            args: vec![url],
        },
        Platform::Other => BrowserCommand {
            program: "xdg-open".to_owned(),
            args: vec![url],
        },
    })
}

/// Start `cmd` (non-blocking: the browser is spawned, not waited on). On
/// Windows the GUI-subsystem app sets `CREATE_NO_WINDOW` so no console
/// flashes.
pub fn spawn_browser(cmd: &BrowserCommand) -> std::io::Result<()> {
    let mut c = std::process::Command::new(&cmd.program);
    c.args(&cmd.args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        /// `CREATE_NO_WINDOW` (winbase.h).
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c.spawn().map(|_| ())
}

/// Open `target` in the system browser on `network` through `opener` (the
/// production opener is [`spawn_browser`]; tests record the command).
/// Regtest (no public explorer) or a refused URL is an error, never a spawn.
pub fn open_explorer(
    network: Chain,
    target: &ExplorerTarget,
    opener: &mut dyn FnMut(&BrowserCommand) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let url = target.url(network);
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let cmd = browser_command(Platform::current(), &url, &system_root)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
    opener(&cmd)
}

/// The input rows, grouped (finding 017, MF-12): a light wallet does not
/// know a foreign input's amount, so a sender who spent 11 coins from one
/// address used to show that address 11 times with no value. Inputs share
/// one row ("×11 inputs") when **every** input of that address has no
/// amount and no asset; the row keeps the first one's position. Inputs with
/// an amount (our own coins — each amount matters), with an asset, or with
/// no address ("Unknown script", "Data (OP_RETURN)") are never grouped. One
/// input stays as it was (no "×1"). Outputs are never grouped.
#[must_use]
pub fn input_rows(inputs: &[ScriptView], network: Chain) -> Vec<ScriptRowView> {
    use std::collections::HashMap;
    let rows: Vec<ScriptRowView> = inputs.iter().map(|v| script_row(v, network)).collect();
    // Per address (its display form): may its inputs share a row?
    let mut groupable: HashMap<&str, bool> = HashMap::new();
    for (v, r) in inputs.iter().zip(&rows) {
        if r.copy_address.is_empty() {
            continue; // no address: never grouped
        }
        let ok = v.value_sats.is_none() && v.asset.is_none();
        groupable
            .entry(r.copy_address.as_str())
            .and_modify(|g| *g &= ok)
            .or_insert(ok);
    }
    let mut out: Vec<ScriptRowView> = Vec::with_capacity(rows.len());
    // Address → the index of its grouped row in `out`.
    let mut at: HashMap<String, usize> = HashMap::new();
    for r in &rows {
        if groupable.get(r.copy_address.as_str()) == Some(&true) {
            if let Some(&i) = at.get(&r.copy_address) {
                out[i].count += 1;
                continue;
            }
            at.insert(r.copy_address.clone(), out.len());
        }
        out.push(r.clone());
    }
    for r in &mut out {
        if r.count > 1 {
            r.value = format!("×{} inputs", r.count);
        }
    }
    out
}

impl TxDetailVm {
    /// An empty screen (nothing selected, loading state clear).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The route this screen occupies.
    #[must_use]
    pub const fn screen() -> Screen {
        Screen::TxDetail
    }

    /// The wallet's chain (set from gui.toml by `main`): address display and
    /// the explorer base.
    pub fn set_network(&mut self, network: Chain) {
        self.network = network;
    }

    /// gui.toml `explorer_links` (finding 019: default on). The Settings
    /// switch pushes it here at once (no restart); turning it off also
    /// drops a notice that is up.
    pub fn set_explorer_links(&mut self, on: bool) {
        self.explorer_links = on;
        if !on {
            self.pending = None;
        }
    }

    /// gui.toml `explorer_notice_seen` (the notice was accepted before).
    pub fn set_explorer_notice_seen(&mut self, seen: bool) {
        self.notice_seen = seen;
    }

    /// The notice was accepted (persisted as gui.toml
    /// `explorer_notice_seen` by the app VM).
    #[must_use]
    pub fn explorer_notice_seen(&self) -> bool {
        self.notice_seen
    }

    /// Replace the browser launcher (the UI tests record the command
    /// instead of starting a browser; production keeps [`spawn_browser`]).
    pub fn set_opener(&mut self, opener: Box<BrowserOpener>) {
        self.opener = opener;
    }

    /// The links render: the setting is on and the network has a public
    /// explorer (mainnet; regtest shows no links). P6-X132: public — the
    /// row menu's "View in explorer" item shows under the same condition.
    pub fn links_live(&self) -> bool {
        self.explorer_links && self.network == Chain::Mainnet
    }

    /// The wallet's chain (P6-X132: the row menu's Copy-address rule needs
    /// its address-display params).
    #[must_use]
    pub fn network(&self) -> Chain {
        self.network
    }

    /// The typed address behind a row's display string — only an address
    /// that is part of the shown transaction (so the browser never gets a
    /// string the screen made up). `None` otherwise.
    #[must_use]
    pub fn explorer_address(&self, display: &str) -> Option<Address> {
        let d = self.detail.as_ref()?;
        let params = params_for(self.network);
        d.inputs
            .iter()
            .chain(&d.outputs)
            .filter_map(|v| v.address.as_ref())
            .find(|a| a.display(params) == display)
            .cloned()
    }

    /// The transaction id link: the shown transaction, typed.
    #[must_use]
    pub fn explorer_tx(&self) -> Option<ExplorerTarget> {
        self.detail
            .as_ref()
            .map(|d| ExplorerTarget::Tx(d.summary.txid))
    }

    /// A link was clicked (finding 019): with the links live, open the
    /// target — or, the first time ever, put the one-time notice up and
    /// hold the target until Open or Cancel. `None` (no target) is ignored.
    pub fn request_explorer(&mut self, target: Option<ExplorerTarget>) -> ExplorerOutcome {
        let Some(target) = target.filter(|_| self.links_live()) else {
            return ExplorerOutcome::Ignored;
        };
        if !self.notice_seen {
            self.pending = Some(target);
            return ExplorerOutcome::NoticeShown;
        }
        self.launch(&target)
    }

    /// The notice's Open: it is never shown again (the app VM persists
    /// that), and the held link opens.
    pub fn confirm_notice(&mut self) -> ExplorerOutcome {
        let Some(target) = self.pending.take() else {
            return ExplorerOutcome::Ignored;
        };
        self.notice_seen = true;
        self.launch(&target)
    }

    /// The notice's Cancel: nothing opens; the next click asks again.
    pub fn cancel_notice(&mut self) {
        self.pending = None;
    }

    /// Start the browser on `target` (typed; [`open_explorer`] refuses
    /// anything outside the explorer base).
    fn launch(&mut self, target: &ExplorerTarget) -> ExplorerOutcome {
        match open_explorer(self.network, target, &mut *self.opener) {
            Ok(()) => ExplorerOutcome::Opened,
            Err(e) => ExplorerOutcome::Failed(e),
        }
    }

    /// Select a tx to show: the load goes in flight until [`Self::apply`]
    /// lands.
    pub fn open(&mut self, txid: Txid) {
        self.pending = None;
        self.txid = Some(txid);
        self.detail = None;
        self.loading = true;
    }

    /// The selected txid (the label write's activity-row target; `None` =
    /// nothing selected).
    #[must_use]
    pub fn txid(&self) -> Option<Txid> {
        self.txid
    }

    /// Copy the selected tx to the clipboard (P6-UI2b, pattern 25): the row
    /// shows the middle-truncated form, Copy hands over the FULL display hex.
    /// A typed error when nothing is selected (the row is hidden then anyway).
    /// The production caller runs this on the command thread (AppVm — the
    /// clipboard object is created there, headless → a typed error, never a
    /// panic); tests drive it straight with a fake clipboard.
    pub fn copy(&self, clipboard: &mut dyn Clipboard) -> Result<(), ClipboardError> {
        let Some(txid) = self.txid else {
            return Err(ClipboardError::new(
                crate::i18n::tr("no transaction selected").into_owned(),
            ));
        };
        clipboard.copy_text(&txid.to_display_hex())
    }

    /// The `Core::tx_detail` result: `Some(d)` = found, `None` = the ledger
    /// does not know the txid → "not found". A fresh load also closes the
    /// label edit (its draft belonged to the previous selection).
    pub fn apply(&mut self, detail: Option<rl_core::api::TxDetail>) {
        self.loading = false;
        self.detail = detail;
        self.label_draft = None;
    }

    /// A tip update (the status-word reference).
    pub fn set_tip(&mut self, height: u32) {
        self.tip_height = Some(height);
    }

    /// P6-X76b: the futures locks (the shown tx's future badge).
    pub fn set_futures(&mut self, locks: Vec<FutureLock>) {
        self.futures = locks;
    }

    /// P6-AS8: the held assets (the same list the activity screen gets —
    /// `apply_aux`) — a mint row's kind line resolves the minted asset's
    /// name + decimals from here.
    pub fn set_assets(&mut self, assets: Vec<AssetBalance>) {
        self.assets = assets;
    }

    /// P6-X76b: the shown tx is a future (the tick re-syncs the screen only
    /// then — its time left moves; nothing else on it does).
    #[must_use]
    pub fn shows_future(&self) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|d| self.futures.iter().any(|l| l.txid == d.summary.txid))
    }

    /// A `TxChanged` flush row: refresh this screen's summary when the txid
    /// matches (the badge follows the new `TxStatus`).
    pub fn apply_tx(&mut self, tx: &TxSummary) {
        if self.txid != Some(tx.txid) {
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            d.summary = tx.clone();
        }
    }

    /// The formatted view (builds the model rows and the status word) at
    /// the wall clock (the future badge's time left ticks with it).
    #[must_use]
    pub fn view(&self) -> DetailView {
        self.view_at(home::unix_now())
    }

    /// The formatted view against `now` (Unix seconds) — the tests pin it.
    #[must_use]
    pub fn view_at(&self, now: i64) -> DetailView {
        let txid = self.txid.map(|t| t.to_display_hex()).unwrap_or_default();
        // P6-UI2b: the row's middle-truncated form of the same hex (Copy
        // hands over the full string above).
        let txid_short = short_id(&txid);
        let Some(d) = self.detail.as_ref() else {
            return DetailView {
                found: false,
                loading: self.loading,
                txid,
                txid_short,
                ..Default::default()
            };
        };
        let s = &d.summary;
        // P6-V13 (finding 018, reverses P6-M9's "Paid by the sender" /
        // "Unknown"): the miner fee shows only when rl-core knows it — every
        // input is ours, so the user paid it (a self-transfer included) —
        // and it is above zero; otherwise the row (and, with no special
        // fee, the whole card) hides.
        let (miner_fee, special_fee) = fee_breakdown(d.miner_fee_sats, d.special_fee_sats);
        // Fable 031 (B5): no special-fee row on a RECEIVED tx — the fee is
        // charged to the sender's tx, so ours shows nothing ("" hides the
        // row). A sent tx keeps it.
        let special_fee = if s.net_sats > 0 {
            String::new()
        } else {
            special_fee
        };
        // P6-BADGE-2 item 3: the status line uses the same words as Activity
        // and Home ("Unconfirmed 1/6" / "Confirmed") — the count is folded
        // into the badge, so there is no separate "n of 6" line.
        let sb = format::status_badge(
            s.status,
            s.height,
            self.tip_height,
            s.instant_locked,
            s.reward.is_some(),
        );
        // P6-X76b: the shown tx's future badge (locked / unlocked, the time
        // left) — the same [`super::futures::badge`] the rows show.
        let fb = self
            .futures
            .iter()
            .find(|l| l.txid == s.txid)
            .map(|l| super::futures::badge(l, self.tip_height, now))
            .unwrap_or_default();
        // P6-X76b item 2 (review C2): the second info line under the time —
        // "Confirmations: N · Block height: H", always on its own line (the
        // screen never formats).
        let confirmations = super::futures::confirmations(s.height, self.tip_height);
        let block_info = match (confirmations, s.height) {
            (Some(n), Some(h)) => crate::i18n::tr_args(
                "Confirmations: {} · Block height: {}",
                &[
                    super::futures::group_digits(u32::try_from(n).unwrap_or(u32::MAX)).as_str(),
                    super::futures::group_digits(h).as_str(),
                ],
            ),
            (None, Some(h)) => crate::i18n::tr_args(
                "Block height: {}",
                &[super::futures::group_digits(h).as_str()],
            ),
            _ => String::new(),
        };
        // P6-AS8: the kind line — the issue words shared with the activity
        // row ([`format::issue_kind_words`]). A mint's name and decimals
        // resolve against the held assets, its amount formats at them.
        // P6-X111: a coinbase (no issue) reads its reward tag instead —
        // "Mining reward" / "Smartnode reward".
        let (name, amount) = match &s.issue {
            Some(IssueKind::Minted { asset_id, amount }) => {
                let meta = self
                    .assets
                    .iter()
                    .find(|a| a.asset_id == *asset_id)
                    .and_then(|a| a.meta.as_ref());
                let name = meta.map(|m| m.name.as_str());
                let amount = meta
                    .zip(*amount)
                    .map(|(m, n)| super::assets::decimal_amount(n, m.decimals));
                (name, amount)
            }
            _ => (None, None),
        };
        let kind = match s.reward {
            Some(RewardTag::MinedAndNode) => {
                crate::i18n::tr("Mining reward + Smartnode reward").into_owned()
            }
            Some(RewardTag::Mined) => crate::i18n::tr("Mining reward").into_owned(),
            Some(RewardTag::Node) => crate::i18n::tr("Smartnode reward").into_owned(),
            _ => format::issue_kind_words(&s.issue, name, amount.as_deref()),
        };
        DetailView {
            found: true,
            loading: self.loading,
            txid,
            txid_short,
            badge: sb.badge,
            badge_label: sb.label,
            instant_locked: sb.instant_locked,
            amount: format::net_amount(s.net_sats),
            time: format::absolute_time(s.timestamp),
            has_fee: !miner_fee.is_empty() || !special_fee.is_empty(),
            miner_fee,
            special_fee,
            label: s.label.clone().unwrap_or_default(),
            kind,
            inputs: input_rows(&d.inputs, self.network),
            inputs_title: crate::i18n::tr_args("Inputs ({})", &[&d.inputs.len().to_string()]),
            outputs: d
                .outputs
                .iter()
                .map(|v| script_row(v, self.network))
                .collect(),
            explorer_links: self.links_live(),
            notice_open: self.pending.is_some(),
            future_label: fb.label,
            future_locked: fb.locked,
            future_text: fb.time_left,
            block_info,
        }
    }

    /// The address the label edit writes (P5-FX-018, the owner's D6 — the
    /// write must land where Core READS labels from, i.e. the outputs): a
    /// SENT tx (net −) labels the PAYEE — the first output that isn't ours;
    /// a RECEIVED tx (net +) labels OUR receiving output's address. A
    /// self-transfer (no foreign output) falls back to our own output; a
    /// net-zero oddity with no ours output falls back to the first output.
    /// `None` when no detail is loaded or no involved output decodes to an
    /// address (the screen hides the edit then — there is no address to
    /// label).
    #[must_use]
    pub fn address(&self) -> Option<Address> {
        let d = self.detail.as_ref()?;
        // The first DECODABLE address on each side (Core's `first_labeled_output`
        // scans every output, so an undecodable script is skipped, not fatal).
        let payee = d
            .outputs
            .iter()
            .filter(|v| !v.is_ours)
            .find_map(|v| v.address.clone());
        let ours = d
            .outputs
            .iter()
            .filter(|v| v.is_ours)
            .find_map(|v| v.address.clone());
        if d.summary.net_sats < 0 {
            // Sent: the payee first (a self-transfer has none — our output).
            payee.or(ours)
        } else {
            // Received (or net zero): our receiving output first.
            ours.or(payee)
        }
    }

    /// Begin the label edit: the field prefills the current label ("" =
    /// none) and targets [`Self::address`]. A no-op without a labelable
    /// address (the screen hides the edit button then).
    pub fn begin_label_edit(&mut self) {
        let Some(address) = self.address() else {
            return;
        };
        let name = self
            .detail
            .as_ref()
            .and_then(|d| d.summary.label.clone())
            .unwrap_or_default();
        self.label_draft = Some(LabelDraft { address, name });
    }

    /// A label edit is open (the screen swaps the read-only line for the
    /// edit field + Save/Cancel then).
    #[must_use]
    pub fn label_editing(&self) -> bool {
        self.label_draft.is_some()
    }

    /// The edit field's text (a copy out for [`sync_to_global`]).
    #[must_use]
    pub fn label_edit_value(&self) -> String {
        self.label_draft
            .as_ref()
            .map(|d| d.name.clone())
            .unwrap_or_default()
    }

    /// The edit field changed (live mirror — a save reads the draft back
    /// through [`Self::label_draft`]).
    pub fn set_label_text(&mut self, t: impl Into<String>) {
        if let Some(d) = self.label_draft.as_mut() {
            d.name = t.into();
        }
    }

    /// Cancel the edit (no write; the read-only line returns).
    pub fn cancel_label_edit(&mut self) {
        self.label_draft = None;
    }

    /// The pending edit (a clone out — the app VM issues the
    /// `Core::set_label` write with it; `None` = not editing).
    #[must_use]
    pub fn label_draft(&self) -> Option<LabelDraft> {
        self.label_draft.clone()
    }

    /// A `Core::set_label` result for the pending edit landed (P5-FX-018):
    /// `Ok` CLOSES the edit and nothing more — the new label is NOT patched
    /// in place. Core resolves a tx's label from its outputs, so the UI
    /// settles the write by RE-READING (the app VM refetches this detail
    /// and refreshes the affected history rows); showing the draft's text
    /// before that read would display a label Core would not return.
    /// `Err` keeps the edit open for a retry (the app VM toasts).
    pub fn finish_label_edit(&mut self, ok: bool) {
        if ok {
            self.label_draft = None; // the edit is done ("" cleared the label)
        }
        // Err: the edit stays open for a retry.
    }
}

/// Render the VM into the `TxDetail` global (called on the Slint thread).
pub fn sync_to_global(app: &App, vm: &TxDetailVm) {
    let v = vm.view();
    let g = app.global::<TxDetailGlobal>();
    g.set_loading(v.loading);
    g.set_found(v.found);
    g.set_txid(SharedString::from(v.txid));
    g.set_txid_short(SharedString::from(v.txid_short));
    g.set_badge_status(v.badge);
    g.set_badge_label(SharedString::from(v.badge_label));
    g.set_instant_locked(v.instant_locked);
    g.set_amount(SharedString::from(v.amount));
    g.set_time(SharedString::from(v.time));
    g.set_miner_fee(SharedString::from(v.miner_fee));
    g.set_special_fee(SharedString::from(v.special_fee));
    g.set_label(SharedString::from(v.label));
    // P6-AS8: the kind line (an issue tx's words; "" hides the row).
    g.set_kind(SharedString::from(v.kind));
    // The label edit (P5-B2-2 decision 1, P5-FX-018): editable = the tx has
    // a labelable output (the payee, or our receiving output); editing = the
    // field is up; the field mirrors the draft.
    g.set_label_editable(vm.address().is_some());
    g.set_label_editing(vm.label_editing());
    g.set_label_edit_value(SharedString::from(vm.label_edit_value()));
    g.set_inputs_title(SharedString::from(v.inputs_title));
    g.set_inputs(ModelRc::new(VecModel::from(
        v.inputs
            .into_iter()
            .map(script_row_model)
            .collect::<Vec<_>>(),
    )));
    g.set_outputs(ModelRc::new(VecModel::from(
        v.outputs
            .into_iter()
            .map(script_row_model)
            .collect::<Vec<_>>(),
    )));
    g.set_has_fee(v.has_fee);
    g.set_explorer_links(v.explorer_links);
    g.set_explorer_notice_open(v.notice_open);
    // P6-X76b: the future badge and the second info line (review C2).
    g.set_future_label(SharedString::from(v.future_label));
    g.set_future_locked(v.future_locked);
    g.set_future_text(SharedString::from(v.future_text));
    g.set_block_info(SharedString::from(v.block_info));
}

/// One row into the Slint struct.
fn script_row_model(r: ScriptRowView) -> ScriptRow {
    ScriptRow {
        address: SharedString::from(r.address),
        copy_address: SharedString::from(r.copy_address),
        value: SharedString::from(r.value),
        ours: r.ours,
        asset: SharedString::from(r.asset),
        count: i32::try_from(r.count).unwrap_or(i32::MAX),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rl_core::Address;
    use rl_core::AssetTransfer;
    use rl_core::api::TxStatus;

    /// A stored-order txid with a single non-zero byte.
    fn txid(n: u8) -> Txid {
        let mut b = [0u8; 32];
        b[31] = n;
        Txid::from_stored(b)
    }

    /// A mainnet P2PKH test address (key hash `[1; 20]` — base58check
    /// verified against the Core `CMainParams` prefix 60).
    const MAINNET_TEST_ADDR: &str = "R9NVxTj2ewfiTUzAfn7FSsq9kxNt6fjaaZ";

    /// A FOREIGN (payee) mainnet P2PKH test address — the node-captured
    /// vector (test-vectors/addresses/mainnet.json), for label-target tests.
    const PAYEE_TEST_ADDR: &str = "RM8DtKBNKwKwdeEPj1EJygtdWrbcQg5UFh";

    fn script(address: bool, ours: bool, value: Option<u64>) -> ScriptView {
        let addr = if address {
            Some(Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address"))
        } else {
            None
        };
        ScriptView {
            script: vec![0x76, 0x41],
            address: addr,
            value_sats: value,
            is_ours: ours,
            asset: None,
        }
    }

    /// A decodable output on an EXPLICIT address (the payee in a sent tx —
    /// `script()` only knows our own address).
    fn script_at(addr: &str, ours: bool, value: Option<u64>) -> ScriptView {
        ScriptView {
            script: vec![0x76, 0x41],
            address: Some(Address::parse(addr, &Params::MAINNET).expect("test address")),
            value_sats: value,
            is_ours: ours,
            asset: None,
        }
    }

    #[test]
    fn status_word_folds_the_confirmation_count() {
        // P6-BADGE-2 item 3: the status line reads "Unconfirmed n/6" until six
        // blocks, then "Confirmed" — the count is folded into the word (no
        // separate "n of 6" line).
        // Mined at 100 under tip 102 → three confirmations → "Unconfirmed 3/6".
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), Some(102), false, false).label,
            "Unconfirmed 3/6"
        );
        // Six blocks (100 under 105) → "Confirmed" (no count).
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), Some(105), false, false).label,
            "Confirmed"
        );
        // A ChainLock (Final) → "Confirmed" from its first block.
        assert_eq!(
            format::status_badge(TxStatus::Final, Some(100), Some(102), false, false).label,
            "Confirmed"
        );
        // InstantSend-locked once in a block → "Confirmed", with the lock.
        let sb = format::status_badge(TxStatus::Confirmed, Some(100), Some(100), true, false);
        assert_eq!(sb.label, "Confirmed");
        assert!(sb.instant_locked);
        // No tip: a mined row can't count → "Unconfirmed" (word only).
        assert_eq!(
            format::status_badge(TxStatus::Confirmed, Some(100), None, false, false).label,
            "Unconfirmed"
        );
    }

    #[test]
    fn fee_lines() {
        assert_eq!(
            fee_breakdown(Some(10_000), Some(200_000_000)),
            ("0.0001 RTM".to_owned(), "2 RTM".to_owned())
        );
        // Unknown miner fee → "" (hidden); zero special → "".
        assert_eq!(fee_breakdown(None, Some(0)), (String::new(), String::new()));
        assert_eq!(
            fee_breakdown(Some(0), Some(0)),
            (String::new(), String::new())
        );
        assert_eq!(fee_breakdown(None, None), (String::new(), String::new()));
    }

    /// P6-V13 (finding 018): the view for `detail` — `(miner_fee, has_fee)`.
    fn fee_of(detail: rl_core::api::TxDetail) -> (String, bool) {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(detail));
        let v = vm.view();
        (v.miner_fee, v.has_fee)
    }

    #[test]
    fn an_incoming_payment_from_a_foreign_sender_has_no_fee() {
        // Finding 018 (reverses P6-M9): the owner's +10 RTM receive, 11
        // foreign inputs — rl-core knows no fee, so the card hides (was
        // "Paid by the sender").
        assert_eq!(
            fee_of(rl_core::api::TxDetail {
                inputs: vec![foreign_p2pkh_input(); 11],
                ..labelled_detail(None)
            }),
            (String::new(), false)
        );
    }

    #[test]
    fn a_kind_line_shows_the_issue_words() {
        // P6-AS8 (asset-create spec §4): the kind line reads the issue
        // words — the create from its payload name, the mint with the held
        // asset's name + its transfer amount at that asset's decimals,
        // "Minted asset" when the asset is unknown — "" for every other tx.
        let held = vec![rl_core::api::AssetBalance {
            asset_id: "aaa".into(),
            meta: Some(rl_core::AssetMeta {
                name: "RLAS1.B4DA".into(),
                decimals: 2,
                unique: false,
            }),
            balance: 100,
            unique_ids: Vec::new(),
        }];
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));

        // The create names its asset from the payload.
        let mut d = labelled_detail(None);
        d.summary.issue = Some(IssueKind::Created {
            name: "RLAS1.B4DA".into(),
        });
        vm.apply(Some(d));
        assert_eq!(vm.view().kind, "Created asset RLAS1.B4DA");

        // A mint whose asset the wallet holds: name + the minted amount at
        // its decimals (1_000_000_000 base units = 10 whole at any decimals;
        // `decimal_amount`'s COIN convention, like the assets screen).
        let mut d = labelled_detail(None);
        d.summary.issue = Some(IssueKind::Minted {
            asset_id: "aaa".into(),
            amount: Some(1_000_000_000),
        });
        vm.apply(Some(d));
        vm.set_assets(held.clone());
        assert_eq!(vm.view().kind, "Minted 10 RLAS1.B4DA");

        // The same mint for an asset the wallet does not hold →
        // "Minted asset" (the short id is not a name).
        vm.set_assets(Vec::new());
        assert_eq!(vm.view().kind, "Minted asset");

        // A plain tx carries no kind line (the row hides).
        vm.apply(Some(labelled_detail(None)));
        assert_eq!(vm.view().kind, "");
    }

    /// A send from our coins: payee + change out, the given inputs/fee.
    fn own_send(inputs: Vec<ScriptView>, fee: Option<u64>) -> rl_core::api::TxDetail {
        rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                net_sats: -1_100,
                ..labelled_detail(None).summary
            },
            inputs,
            outputs: vec![
                script_at(PAYEE_TEST_ADDR, false, Some(1_000)),
                script(true, true, Some(900)),
            ],
            miner_fee_sats: fee,
            special_fee_sats: None,
        }
    }

    #[test]
    fn an_own_send_with_all_own_inputs_shows_its_fee() {
        assert_eq!(
            fee_of(own_send(vec![script(true, true, Some(2_000))], Some(100))),
            ("0.000001 RTM".to_owned(), true)
        );
    }

    #[test]
    fn an_own_send_with_a_foreign_input_has_no_fee() {
        // rl-core reports no fee (one input is not ours): no card (was
        // "Unknown").
        assert_eq!(
            fee_of(own_send(
                vec![script(true, true, Some(2_000)), foreign_p2pkh_input()],
                None
            )),
            (String::new(), false)
        );
    }

    #[test]
    fn a_self_transfer_shows_its_fee() {
        // Every input and output ours: the user paid the fee — shown.
        let d = rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                net_sats: -100,
                ..labelled_detail(None).summary
            },
            inputs: vec![script(true, true, Some(1_000))],
            outputs: vec![script(true, true, Some(900))],
            miner_fee_sats: Some(100),
            special_fee_sats: None,
        };
        assert_eq!(fee_of(d), ("0.000001 RTM".to_owned(), true));
        // A zero fee stays hidden, as before.
        assert_eq!(
            fee_of(own_send(vec![script(true, true, Some(2_000))], Some(0))),
            (String::new(), false)
        );
    }

    #[test]
    fn a_special_fee_alone_keeps_the_card() {
        // A sent future whose miner fee is unknown still shows the card for
        // its special-fee row (the row's own rule is unchanged).
        let mut d = own_send(
            vec![script(true, true, Some(2_000)), foreign_p2pkh_input()],
            None,
        );
        d.special_fee_sats = Some(200_000_000);
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(d));
        let v = vm.view();
        assert!(v.has_fee);
        assert_eq!(v.miner_fee, "");
        assert_eq!(v.special_fee, "2 RTM");
    }

    /// A foreign P2PKH input as rl-core reports it (P6-M9): its scriptSig
    /// (a DER-shaped signature push + a 33-byte key push), the address that
    /// key names, no value (no previous output in a light wallet).
    fn foreign_p2pkh_input() -> ScriptView {
        let mut script_sig = vec![71, 0x30];
        script_sig.extend([0x11; 70]);
        script_sig.push(33);
        script_sig.push(0x02);
        script_sig.extend([0x33; 32]);
        ScriptView {
            script: script_sig,
            address: Some(Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("test address")),
            value_sats: None,
            is_ours: false,
            asset: None,
        }
    }

    #[test]
    fn a_p2pkh_input_shows_its_address_without_an_amount() {
        // P6-M9 (FINDINGS M12): each input read "Unknown script —".
        let r = script_row(&foreign_p2pkh_input(), Chain::Mainnet);
        assert_eq!(r.address, PAYEE_TEST_ADDR, "the address its key names");
        assert_eq!(r.value, "", "no amount: the previous output is unknown");
        assert_eq!(r.copy_address, PAYEE_TEST_ADDR, "the copy icon's text");
        assert!(!r.ours);
        assert_eq!(r.count, 1);
    }

    // ── P6-V13 (finding 017): repeated amount-less input addresses ─────────

    #[test]
    fn eleven_same_address_foreign_inputs_are_one_row() {
        // The owner's +10 RTM receive: 11 coins from one sender used to be 11
        // identical rows with no amounts (this test pinned 11 rows before).
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![foreign_p2pkh_input(); 11],
            ..labelled_detail(None)
        }));
        let v = vm.view();
        assert_eq!(v.inputs.len(), 1, "one row for the one address");
        let r = &v.inputs[0];
        assert_eq!(r.address, PAYEE_TEST_ADDR);
        assert_eq!(
            r.copy_address, PAYEE_TEST_ADDR,
            "the copy icon copies it once"
        );
        assert_eq!(r.count, 11);
        assert_eq!(r.value, "×11 inputs");
        assert_eq!(v.inputs_title, "Inputs (11)", "the total stays visible");
    }

    /// A foreign amount-less input from `addr`.
    fn foreign_from(addr: &str) -> ScriptView {
        ScriptView {
            address: Some(Address::parse(addr, &Params::MAINNET).expect("test address")),
            ..foreign_p2pkh_input()
        }
    }

    #[test]
    fn grouping_keeps_first_seen_order_and_skips_amounts_and_unknown_scripts() {
        let (a, b) = (PAYEE_TEST_ADDR, MAINNET_TEST_ADDR);
        // A, B, A (no amounts) ⇒ A (×2), B — A keeps its first position.
        let rows = input_rows(
            &[foreign_from(a), foreign_from(b), foreign_from(a)],
            Chain::Mainnet,
        );
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.address.as_str(), r.count, r.value.as_str()))
            .collect();
        assert_eq!(got, vec![(a, 2, "×2 inputs"), (b, 1, "")]);

        // An own input with an amount plus two foreign ones from one address
        // ⇒ 2 rows (the own coin keeps its amount, never grouped).
        let rows = input_rows(
            &[
                script(true, true, Some(2_000)),
                foreign_from(a),
                foreign_from(a),
            ],
            Chain::Mainnet,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].count, rows[0].value.as_str()), (1, "0.00002 RTM"));
        assert_eq!((rows[1].count, rows[1].value.as_str()), (2, "×2 inputs"));

        // One address with an amount on ANY of its inputs is not grouped.
        let mut priced = foreign_from(a);
        priced.value_sats = Some(5);
        let rows = input_rows(&[foreign_from(a), priced], Chain::Mainnet);
        assert_eq!(rows.len(), 2, "an address with a known amount stays split");

        // Address-less inputs are never grouped.
        let unknown = ScriptView {
            script: vec![0x00, 0x47],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        };
        let rows = input_rows(&[unknown.clone(), unknown], Chain::Mainnet);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .all(|r| r.address == "Unknown script" && r.count == 1)
        );
    }

    #[test]
    fn outputs_are_never_grouped() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        let out = ScriptView {
            value_sats: None,
            ..script_at(PAYEE_TEST_ADDR, false, None)
        };
        vm.apply(Some(rl_core::api::TxDetail {
            outputs: vec![out.clone(), out],
            ..labelled_detail(None)
        }));
        let v = vm.view();
        assert_eq!(v.outputs.len(), 2);
        assert!(v.outputs.iter().all(|r| r.count == 1));
    }

    #[test]
    fn a_non_p2pkh_input_is_an_unknown_script() {
        // A foreign input whose scriptSig names no address (a P2SH spend:
        // OP_0 <sig> <redeem script>): only now "Unknown script".
        let v = ScriptView {
            script: vec![0x00, 0x47, 0x30, 0x44],
            address: None,
            value_sats: None,
            is_ours: false,
            asset: None,
        };
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.address, "Unknown script");
        assert_eq!(r.value, "—", "neither an address nor a value");
        assert_eq!(r.copy_address, "", "nothing to copy: no icon");
        // An empty script is not "unknown": it is empty.
        let r = script_row(
            &ScriptView {
                script: Vec::new(),
                ..v
            },
            Chain::Mainnet,
        );
        assert_eq!(r.address, "Empty script");
        assert_eq!(r.copy_address, "");
    }

    #[test]
    fn row_forms() {
        // An RTM row: the display address and the formatted value.
        let r = script_row(&script(true, true, Some(50_000_000)), Chain::Mainnet);
        assert!(r.address.starts_with('R'));
        assert_eq!(r.copy_address, MAINNET_TEST_ADDR, "the full address");
        assert_eq!(r.value, "0.5 RTM");
        assert!(r.ours);
        assert_eq!(r.asset, "");
        // Address-less script: labelled by what it is, not a bare "—".
        let r = script_row(&script(false, false, None), Chain::Mainnet);
        assert_eq!(r.address, "Unknown script");
        assert_eq!(r.value, "—");
        assert!(!r.ours);
        // An OP_RETURN output (0x6a prefix) is data.
        let mut v = script(false, false, Some(0));
        v.script = vec![0x6a, 0x04, 0xde, 0xad];
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.address, "Data (OP_RETURN)");
    }

    #[test]
    fn script_labels() {
        // 0x6a is Core's OP_RETURN (src/script/script.h:84).
        assert_eq!(script_label(&[0x6a]), "Data (OP_RETURN)");
        assert_eq!(script_label(&[0x6a, 0x04]), "Data (OP_RETURN)");
        assert_eq!(script_label(&[0x76, 0x41]), "Unknown script");
        assert_eq!(script_label(&[]), "Empty script");
    }

    #[test]
    fn row_asset_reference() {
        let mut v = script(true, false, Some(100));
        v.asset = Some(AssetTransfer {
            asset_id: txid(7).to_display_hex(),
            amount: 1,
            is_unique: true,
            unique_id: Some(5),
        });
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.asset, format!("{} #5", txid(7).to_display_hex()));
        v.asset.as_mut().unwrap().is_unique = false;
        let r = script_row(&v, Chain::Mainnet);
        assert_eq!(r.asset, txid(7).to_display_hex());
    }

    // ── P6-V13 (finding 019): explorer URLs and the safe launch ───────────

    #[test]
    fn explorer_urls_use_the_explorer_paths_on_mainnet_only() {
        let t = txid(1);
        assert_eq!(
            explorer_tx_url(Chain::Mainnet, &t),
            format!("https://explorer.raptoreum.com/transaction/{t}")
        );
        let a = Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("test address");
        assert_eq!(
            explorer_address_url(Chain::Mainnet, &a),
            format!("https://explorer.raptoreum.com/address/{PAYEE_TEST_ADDR}")
        );
        assert_eq!(explorer_tx_url(Chain::Regtest, &t), "");
        assert_eq!(explorer_address_url(Chain::Regtest, &a), "");
    }

    #[test]
    fn the_browser_command_per_platform_has_no_shell() {
        let url = format!("https://explorer.raptoreum.com/transaction/{}", txid(1));
        assert_eq!(
            browser_command(Platform::Windows, &url, "C:\\Windows").expect("allowed"),
            BrowserCommand {
                program: "C:\\Windows\\explorer.exe".to_owned(),
                args: vec![url.clone()],
            }
        );
        assert_eq!(
            browser_command(Platform::MacOs, &url, "").expect("allowed"),
            BrowserCommand {
                program: "open".to_owned(),
                args: vec![url.clone()],
            }
        );
        let addr_url = format!("https://explorer.raptoreum.com/address/{PAYEE_TEST_ADDR}");
        assert_eq!(
            browser_command(Platform::Other, &addr_url, "").expect("allowed"),
            BrowserCommand {
                program: "xdg-open".to_owned(),
                args: vec![addr_url],
            }
        );
        for p in [Platform::Windows, Platform::MacOs, Platform::Other] {
            let c = browser_command(p, &url, "C:\\Windows").expect("allowed");
            assert!(
                !c.program.contains("cmd") && !c.program.ends_with("sh"),
                "no shell: {}",
                c.program
            );
        }
    }

    #[test]
    fn a_url_outside_the_explorer_is_refused() {
        for bad in [
            "",
            "https://example.com/transaction/ab",
            "https://explorer.raptoreum.com.evil.example/transaction/ab",
            "https://explorer.raptoreum.com/tx/ab",
            "https://explorer.raptoreum.com/transaction/",
            "https://explorer.raptoreum.com/transaction/ab&calc",
            "https://explorer.raptoreum.com/transaction/ab|x",
            "https://explorer.raptoreum.com/address/R%20x",
            "https://explorer.raptoreum.com/address/R^x",
            "https://explorer.raptoreum.com/address/../x",
            "http://explorer.raptoreum.com/transaction/ab",
        ] {
            for p in [Platform::Windows, Platform::MacOs, Platform::Other] {
                assert!(
                    browser_command(p, bad, "C:\\Windows").is_err(),
                    "{bad:?} must be refused on {p:?}"
                );
            }
        }
        // Regtest builds no URL at all: the open is refused, never spawned.
        let mut spawned = false;
        let r = open_explorer(Chain::Regtest, &ExplorerTarget::Tx(txid(1)), &mut |_| {
            spawned = true;
            Ok(())
        });
        assert!(r.is_err());
        assert!(!spawned, "nothing started");
    }

    // ── P6-X75 (the owner, 11-27): links open in the user's default browser ──

    /// Words that name a browser, a shell, or the legacy URL handler that
    /// opened Edge on the owner's Windows 11 with Firefox as the default.
    const NAMED_LAUNCHERS: [&str; 10] = [
        "msedge",
        "microsoft-edge",
        "iexplore",
        "firefox",
        "chrome",
        "url.dll",
        "fileprotocolhandler",
        "rundll32",
        "cmd",
        "powershell",
    ];

    /// The Windows launch hands the URL, alone, to the Windows shell
    /// (`explorer.exe <url>`), which opens it with the user's default https
    /// handler: no browser is named, and the URL is the only argument.
    #[test]
    fn windows_opens_the_default_browser_and_names_none() {
        let url = format!("https://explorer.raptoreum.com/transaction/{}", txid(1));
        for root in ["C:\\Windows", "C:\\Windows\\"] {
            let c = browser_command(Platform::Windows, &url, root).expect("allowed");
            assert_eq!(
                c,
                BrowserCommand {
                    program: "C:\\Windows\\explorer.exe".to_owned(),
                    args: vec![url.clone()],
                }
            );
            let all = format!("{} {}", c.program, c.args.join(" ")).to_ascii_lowercase();
            for named in NAMED_LAUNCHERS {
                assert!(!all.contains(named), "names {named:?}: {all}");
            }
        }
    }

    /// A code-level check: no production code in rl-gui names a browser or
    /// the legacy URL handler, so no launch path can skip the user's default
    /// browser. Each file is read up to its first `#[cfg(test)]` (the test
    /// modules, this list's among them, are skipped).
    #[test]
    fn no_gui_code_names_a_browser() {
        fn scan(dir: &std::path::Path, hits: &mut Vec<String>) {
            let entries = std::fs::read_dir(dir).expect("read the source dir");
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scan(&path, hits);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).expect("read a source file");
                    let code = text.split("#[cfg(test)]").next().unwrap_or("");
                    let code = code.to_ascii_lowercase();
                    for named in [
                        "msedge",
                        "microsoft-edge",
                        "iexplore",
                        "url.dll",
                        "fileprotocolhandler",
                    ] {
                        if code.contains(named) {
                            hits.push(format!("{}: {named}", path.display()));
                        }
                    }
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut hits = Vec::new();
        scan(&src, &mut hits);
        assert!(hits.is_empty(), "a launch path names a browser: {hits:?}");
    }

    /// The URL builder: every link is https; a txid link carries exactly a
    /// [`Txid`]'s display form (64 lowercase hex characters) and an address
    /// link only base58 characters at an address's length (26 to 35).
    #[test]
    fn a_txid_link_needs_64_hex_characters() {
        let t = Txid::from_stored([0xab; 32]);
        let hex64 = t.to_string();
        assert_eq!(hex64.len(), 64);
        let ok_tx = format!("{MAINNET_EXPLORER_BASE}/transaction/{hex64}");
        assert_eq!(ExplorerTarget::Tx(t).url(Chain::Mainnet), ok_tx);
        let a = Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("test address");
        let ok_addr = format!("{MAINNET_EXPLORER_BASE}/address/{PAYEE_TEST_ADDR}");
        assert_eq!(ExplorerTarget::Address(a).url(Chain::Mainnet), ok_addr);
        let bad_tx = [
            "ab".to_owned(),
            hex64[1..].to_owned(),
            format!("{hex64}a"),
            hex64.to_ascii_uppercase(),
            format!("g{}", &hex64[1..]),
            PAYEE_TEST_ADDR.to_owned(),
        ];
        let bad_addr = [
            "R".to_owned(),
            format!("R{}", "0".repeat(33)),
            PAYEE_TEST_ADDR.replace('K', "l"),
            PAYEE_TEST_ADDR.replace('K', "I"),
            format!("{PAYEE_TEST_ADDR}{PAYEE_TEST_ADDR}"),
            hex64.clone(),
        ];
        for p in [Platform::Windows, Platform::MacOs, Platform::Other] {
            for ok in [&ok_tx, &ok_addr] {
                let c = browser_command(p, ok, "C:\\Windows").expect("allowed");
                assert_eq!(c.args.last(), Some(ok), "the URL goes as is on {p:?}");
                assert!(ok.starts_with("https://"));
            }
            for id in &bad_tx {
                let url = format!("{MAINNET_EXPLORER_BASE}/transaction/{id}");
                assert!(
                    browser_command(p, &url, "C:\\Windows").is_err(),
                    "{url:?} must be refused on {p:?}"
                );
            }
            for id in &bad_addr {
                let url = format!("{MAINNET_EXPLORER_BASE}/address/{id}");
                assert!(
                    browser_command(p, &url, "C:\\Windows").is_err(),
                    "{url:?} must be refused on {p:?}"
                );
            }
        }
    }

    /// The recorded launches (the opener seam).
    type Recorded = std::rc::Rc<std::cell::RefCell<Vec<BrowserCommand>>>;

    /// A VM on a loaded receive with a recording opener.
    fn vm_with_recorder() -> (TxDetailVm, Recorded) {
        let rec: Recorded = std::rc::Rc::default();
        let sink = rec.clone();
        let mut vm = TxDetailVm::new();
        vm.set_opener(Box::new(move |c: &BrowserCommand| {
            sink.borrow_mut().push(c.clone());
            Ok(())
        }));
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![foreign_p2pkh_input(); 2],
            ..labelled_detail(None)
        }));
        (vm, rec)
    }

    #[test]
    fn links_are_on_by_default_and_follow_the_setting_and_network() {
        let (mut vm, _) = vm_with_recorder();
        assert!(vm.view().explorer_links, "on by default (the owner, 11-22)");
        vm.set_explorer_links(false);
        assert!(!vm.view().explorer_links);
        vm.set_explorer_links(true);
        vm.set_network(Chain::Regtest);
        assert!(!vm.view().explorer_links, "regtest shows no links");
    }

    #[test]
    fn the_first_click_shows_the_notice_once_then_opens_directly() {
        let (mut vm, rec) = vm_with_recorder();
        // First click: the notice, nothing opened.
        let t = vm.explorer_tx();
        assert!(matches!(
            vm.request_explorer(t),
            ExplorerOutcome::NoticeShown
        ));
        assert!(vm.view().notice_open);
        assert!(rec.borrow().is_empty());
        // Cancel: nothing opens; the next click asks again.
        vm.cancel_notice();
        assert!(!vm.view().notice_open);
        assert!(rec.borrow().is_empty());
        let target = vm
            .explorer_address(PAYEE_TEST_ADDR)
            .map(ExplorerTarget::Address);
        assert!(matches!(
            vm.request_explorer(target),
            ExplorerOutcome::NoticeShown
        ));
        // Open: the held address opens, the notice is seen for good.
        assert!(matches!(vm.confirm_notice(), ExplorerOutcome::Opened));
        assert!(vm.explorer_notice_seen());
        assert!(!vm.view().notice_open);
        // Later clicks open at once.
        let t = vm.explorer_tx();
        assert!(matches!(vm.request_explorer(t), ExplorerOutcome::Opened));
        let urls: Vec<String> = rec
            .borrow()
            .iter()
            .map(|c| c.args.last().cloned().unwrap_or_default())
            .collect();
        assert_eq!(
            urls,
            vec![
                format!("https://explorer.raptoreum.com/address/{PAYEE_TEST_ADDR}"),
                format!("https://explorer.raptoreum.com/transaction/{}", txid(1)),
            ]
        );
    }

    #[test]
    fn only_addresses_of_the_shown_tx_open_and_off_or_regtest_open_nothing() {
        let (mut vm, rec) = vm_with_recorder();
        vm.set_explorer_notice_seen(true);
        // A string that is not an address of this tx: no target.
        assert_eq!(vm.explorer_address("R-not-here"), None);
        assert!(matches!(
            vm.request_explorer(None),
            ExplorerOutcome::Ignored
        ));
        vm.set_explorer_links(false);
        let t = vm.explorer_tx();
        assert!(matches!(vm.request_explorer(t), ExplorerOutcome::Ignored));
        vm.set_explorer_links(true);
        vm.set_network(Chain::Regtest);
        let t = vm.explorer_tx();
        assert!(matches!(vm.request_explorer(t), ExplorerOutcome::Ignored));
        assert!(rec.borrow().is_empty(), "nothing started");
    }

    #[test]
    fn turning_links_off_drops_an_open_notice() {
        let (mut vm, rec) = vm_with_recorder();
        let t = vm.explorer_tx();
        let _ = vm.request_explorer(t);
        assert!(vm.view().notice_open);
        vm.set_explorer_links(false);
        assert!(!vm.view().notice_open);
        assert!(matches!(vm.confirm_notice(), ExplorerOutcome::Ignored));
        assert!(rec.borrow().is_empty());
    }

    #[test]
    fn open_apply_roundtrip_and_tx_change() {
        let mut vm = TxDetailVm::new();
        assert!(!vm.view().loading);
        assert!(!vm.view().found);

        vm.open(txid(1));
        assert!(vm.view().loading);
        assert!(!vm.view().found);

        // Six confirmations (100 under 105) → "Confirmed" (no count).
        vm.set_tip(105);
        let mut d = rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: 50_000_000,
                height: Some(100),
                timestamp: 1_700_000_000,
                label: Some("alice".to_owned()),
                instant_locked: false,
                consolidation: false,
                reward: None,
                kind: Default::default(),
                issue: None,
            },
            inputs: vec![script(true, true, Some(100_000_000))],
            outputs: vec![script(true, false, Some(50_000_000))],
            miner_fee_sats: None, // a receive: rl-core knows no fee
            special_fee_sats: None,
        };
        vm.apply(Some(d.clone()));
        let v = vm.view();
        assert!(v.found);
        assert!(!v.loading);
        assert_eq!(v.badge, BadgeStatus::Confirmed);
        assert_eq!(v.badge_label, "Confirmed"); // the word, no count
        assert_eq!(v.amount, "+0.5 RTM");
        // P6-V13 (finding 018): a receive shows no fee (none known).
        assert_eq!(v.miner_fee, "");
        assert!(!v.has_fee, "no fee card");
        assert_eq!(v.special_fee, "");
        assert_eq!(v.label, "alice");
        assert_eq!(v.inputs.len(), 1);
        assert_eq!(v.outputs.len(), 1);
        assert!(v.explorer_links, "finding 019: links on by default");

        // A TxChanged for the same txid refreshes the summary: a freshly
        // unmined payment reads "Unconfirmed 0/6".
        d.summary.status = TxStatus::Unconfirmed;
        d.summary.height = None;
        vm.apply_tx(&d.summary);
        let v = vm.view();
        assert_eq!(v.badge, BadgeStatus::Pending);
        assert_eq!(v.badge_label, "Unconfirmed 0/6");

        // A TxChanged for another txid: untouched.
        let other = rl_core::api::TxSummary {
            txid: txid(2),
            status: TxStatus::Dropped,
            net_sats: 0,
            height: None,
            timestamp: 0,
            label: None,
            instant_locked: false,
            consolidation: false,
            reward: None,
            kind: Default::default(),
            issue: None,
        };
        vm.apply_tx(&other);
        assert_eq!(vm.view().badge, BadgeStatus::Pending);
    }

    #[test]
    fn apply_none_is_not_found() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(9));
        vm.apply(None);
        let v = vm.view();
        assert!(!v.loading);
        assert!(!v.found);
        assert_eq!(v.txid, txid(9).to_display_hex());
    }

    /// A loaded RECEIVED payment (net +): the foreign payer's coin in, OUR
    /// receiving output at MAINNET_TEST_ADDR out (P5-FX-018: the label edit
    /// targets an OUTPUT — for a received tx, this one).
    fn labelled_detail(label: Option<&str>) -> rl_core::api::TxDetail {
        rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: 1_000,
                height: Some(10),
                timestamp: 0,
                label: label.map(str::to_owned),
                instant_locked: false,
                consolidation: false,
                reward: None,
                kind: Default::default(),
                issue: None,
            },
            inputs: vec![script(false, false, Some(2_000))],
            outputs: vec![script(true, true, Some(1_000))],
            miner_fee_sats: None,
            special_fee_sats: None,
        }
    }

    #[test]
    fn label_edit_prefills_and_saves_through_the_draft() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        // Our receiving output carries MAINNET_TEST_ADDR — that is the
        // address the edit writes (P5-FX-018: received txs label the
        // receiving output).
        let expected = Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address");
        assert_eq!(vm.address(), Some(expected.clone()));
        assert!(!vm.label_editing());

        vm.begin_label_edit();
        assert!(vm.label_editing());
        assert_eq!(vm.label_edit_value(), "alice", "the field prefills");
        vm.set_label_text("Alice P.");
        let draft = vm.label_draft().expect("the pending edit");
        assert_eq!(draft.address, expected);
        assert_eq!(draft.name, "Alice P.");

        // The write lands: the edit closes, but the label is NOT patched in
        // place — the screen keeps showing what Core last returned…
        vm.finish_label_edit(true);
        assert!(!vm.label_editing());
        assert_eq!(vm.view().label, "alice", "no optimistic patch");
        assert_eq!(vm.label_edit_value(), "", "the field is down");
        // …until the re-read (the app VM refetches the detail) settles it.
        vm.apply(Some(labelled_detail(Some("Alice P."))));
        assert_eq!(vm.view().label, "Alice P.", "the re-read shows the write");
    }

    #[test]
    fn the_address_to_label_follows_the_direction() {
        let payee =
            Address::parse(PAYEE_TEST_ADDR, &Params::MAINNET).expect("the payee vector parses");
        let mut vm = TxDetailVm::new();

        // A SENT tx (net −): the payee's output FIRST, our change after —
        // the label goes on the PAYEE, not the change address (and never
        // on the input the coin was spent from).
        vm.open(txid(1));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(1),
                status: TxStatus::Confirmed,
                net_sats: -1_000,
                height: Some(10),
                timestamp: 0,
                label: None,
                instant_locked: false,
                consolidation: false,
                reward: None,
                kind: Default::default(),
                issue: None,
            },
            inputs: vec![script(true, true, Some(2_000))],
            outputs: vec![
                script_at(PAYEE_TEST_ADDR, false, Some(1_000)), // the payee
                script(true, true, Some(900)),                  // change to us
            ],
            miner_fee_sats: None,
            special_fee_sats: None,
        }));
        assert_eq!(
            vm.address(),
            Some(payee.clone()),
            "a sent tx labels its payee"
        );

        // A RECEIVED tx (net +): our receiving output is labelled.
        vm.open(txid(2));
        vm.apply(Some(labelled_detail(None)));
        let ours = Address::parse(MAINNET_TEST_ADDR, &Params::MAINNET).expect("test address");
        assert_eq!(
            vm.address(),
            Some(ours.clone()),
            "a received tx labels its receiving output"
        );

        // A SELF-TRANSFER (net −, every output ours): no foreign output —
        // the label falls back to our own output.
        vm.open(txid(3));
        vm.apply(Some(rl_core::api::TxDetail {
            summary: rl_core::api::TxSummary {
                txid: txid(3),
                status: TxStatus::Confirmed,
                net_sats: -100,
                height: Some(11),
                timestamp: 0,
                label: None,
                instant_locked: false,
                consolidation: false,
                reward: None,
                kind: Default::default(),
                issue: None,
            },
            inputs: vec![script(true, true, Some(1_000))],
            outputs: vec![script(true, true, Some(900))],
            miner_fee_sats: None,
            special_fee_sats: None,
        }));
        assert_eq!(
            vm.address(),
            Some(ours),
            "a self-transfer labels our output"
        );
    }

    #[test]
    fn label_edit_without_a_labelable_output_is_a_noop() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        // Received, but our output's script does not decode to an address
        // (and there is no foreign output either) — nothing to label.
        vm.apply(Some(rl_core::api::TxDetail {
            inputs: vec![script(false, false, Some(1_000))],
            outputs: vec![script(false, true, Some(1_000))],
            ..labelled_detail(None)
        }));
        assert_eq!(vm.address(), None, "no decodable output — nothing to label");
        vm.begin_label_edit();
        assert!(!vm.label_editing(), "the edit cannot open");
    }

    #[test]
    fn label_edit_error_keeps_the_draft_open() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(None)));
        vm.begin_label_edit();
        vm.set_label_text("Bob");
        vm.finish_label_edit(false);
        assert!(vm.label_editing(), "the retry keeps the edit open");
        assert_eq!(vm.label_edit_value(), "Bob");
        assert_eq!(vm.view().label, "", "the failed write changed nothing");
    }

    #[test]
    fn label_edit_clears_with_an_empty_name() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        vm.begin_label_edit();
        vm.set_label_text("");
        // A successful clear closes the edit; the old label stands until
        // the re-read (Core's fresh read carries no label).
        vm.finish_label_edit(true);
        assert!(!vm.label_editing());
        assert_eq!(vm.view().label, "alice", "no optimistic patch");
        vm.apply(Some(labelled_detail(None)));
        assert_eq!(vm.view().label, "", "the re-read shows the cleared label");
    }

    #[test]
    fn a_fresh_load_closes_the_label_edit() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(None)));
        vm.begin_label_edit();
        assert!(vm.label_editing());
        vm.open(txid(2));
        vm.apply(Some(labelled_detail(Some("carol"))));
        assert!(
            !vm.label_editing(),
            "the draft belonged to the old selection"
        );
    }

    #[test]
    fn cancel_label_edit_drops_the_draft() {
        let mut vm = TxDetailVm::new();
        vm.open(txid(1));
        vm.apply(Some(labelled_detail(Some("alice"))));
        vm.begin_label_edit();
        vm.set_label_text("nope");
        vm.cancel_label_edit();
        assert!(!vm.label_editing());
        assert_eq!(vm.label_draft(), None);
        assert_eq!(vm.view().label, "alice", "no write: the label stands");
    }

    // ── P6-UI2b: the txid row's truncated form and the full-txid copy ────

    /// A fake clipboard (pattern 25): records what it was asked to copy.
    #[derive(Default)]
    struct FakeClipboard {
        copied: Vec<String>,
    }

    impl Clipboard for FakeClipboard {
        fn copy_text(&mut self, text: &str) -> Result<(), ClipboardError> {
            self.copied.push(text.to_string());
            Ok(())
        }
    }

    /// The P6-UI2b fixture txid, by its DISPLAY hex (the 64-char form the
    /// row truncates and Copy copies; stored bytes are its reverse — AGENTS
    /// rule 7). Head and tail differ, so a wrong truncation cannot hide.
    const FIXTURE_TXID_DISPLAY: &str =
        "8f091a2d00000000000000000000000000000000000000000000000014e4ba6e";

    fn fixture_txid() -> Txid {
        Txid::from_display_hex(FIXTURE_TXID_DISPLAY).expect("fixture hex parses")
    }

    #[test]
    fn short_id_middle_truncates_the_display_hex() {
        // 64 hex chars: first 8 + "…" + last 8 (the middle 48 dropped).
        assert_eq!(short_id(FIXTURE_TXID_DISPLAY), "8f091a2d…14e4ba6e");
        // The boundary: 16 chars stay whole (truncating would keep only 8).
        assert_eq!(short_id("0123456789abcdef"), "0123456789abcdef");
        // 17 chars truncate (head 8 + tail 8 overlap by one char).
        assert_eq!(short_id("0123456789abcdeff"), "01234567…9abcdeff");
        // An empty id stays empty (the row is hidden while none selected).
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn the_view_carries_the_truncated_form_of_the_full_hex() {
        let mut vm = TxDetailVm::new();
        vm.open(fixture_txid());
        // Before the detail lands (loading): the truncated row still has its
        // id (the selection predates the fetch) and the full hex rides along.
        let v = vm.view();
        assert!(v.loading);
        assert_eq!(v.txid, FIXTURE_TXID_DISPLAY, "the full display hex");
        assert_eq!(
            v.txid_short, "8f091a2d…14e4ba6e",
            "the row's middle-truncated form"
        );
        // With the detail (found): both forms stand.
        vm.apply(Some(labelled_detail(None)));
        let v = vm.view();
        assert!(v.found);
        assert_eq!(v.txid, FIXTURE_TXID_DISPLAY);
        assert_eq!(v.txid_short, "8f091a2d…14e4ba6e");
        // Nothing selected: both forms are empty (the row hides).
        assert_eq!(TxDetailVm::new().view().txid, "");
        assert_eq!(TxDetailVm::new().view().txid_short, "");
    }

    #[test]
    fn copy_puts_the_full_txid_on_the_clipboard() {
        // Pattern 25: the row shows the truncated form; Copy hands over the
        // FULL display hex — exactly one string, nothing truncated.
        let mut vm = TxDetailVm::new();
        vm.open(fixture_txid());
        vm.apply(Some(labelled_detail(None)));
        let mut fake = FakeClipboard::default();
        vm.copy(&mut fake).expect("copy succeeds");
        assert_eq!(
            fake.copied,
            vec![FIXTURE_TXID_DISPLAY.to_owned()],
            "exactly the full hex — not the row's truncated form"
        );
    }

    #[test]
    fn copy_without_a_selection_errors_and_writes_nothing() {
        let vm = TxDetailVm::new();
        let mut fake = FakeClipboard::default();
        assert!(vm.copy(&mut fake).is_err(), "no selection → typed error");
        assert!(fake.copied.is_empty(), "nothing reached the clipboard");
    }
}

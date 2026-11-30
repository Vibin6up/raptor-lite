//! Owned assets and minting (P6-AS10): what the wallet's own assets add to
//! the Assets list and the asset page (the owner block, the Mint button and
//! why it is off), the mint review sheet's rows, and the words for a mint
//! the wallet or the network refused.
//!
//! Core owns the rules: `Core::draft_asset_mint` checks everything again and
//! the confirm checks it once more. The checks here only decide whether the
//! button is on, so a press is never a surprise.

use rl_core::api::{AssetMintDraft, Core, CoreError, OwnedAsset};
use rl_core::{Address, Params};
use tokio::runtime::Runtime;

use crate::App;
use crate::vm::assets::AssetsVm;
use crate::vm::format::{self, group_digits};
use crate::vm::{send, tools};

/// An owned asset that is not in a block yet (the list row's second line and
/// the page's badge).
pub const WAITING_ROW: &str = "Waiting for the first block";
/// Why Mint is off: the asset is not in a block yet (Core's own sentence, as
/// are the next four).
pub const WAITING_FIRST_BLOCK: &str = "Waiting for the asset's first block.";
/// Why Mint is off: a mint of this asset is not in a block yet.
pub const MINT_PENDING: &str = "A mint is waiting for a block.";
/// Why Mint is off: the wallet is not synced to the tip.
pub const NOT_SYNCED: &str = "The wallet is still syncing. Wait for sync to finish, then mint.";
/// Core does not count this asset as this wallet's.
pub const NOT_OWNED: &str = "This wallet doesn't own this asset, so it can't mint it.";
/// The supply or the asset's data moved between the review and Confirm.
pub const MINT_CHANGED: &str =
    "The asset's mints changed while you were reviewing. Nothing was sent. Review again.";
/// Why Mint is off: the asset's metadata is not verified (the page's own
/// line for Send).
pub const UNVERIFIED: &str = "Metadata unverified — sending disabled.";
/// The page's `Mint to` value when the target is the owner address.
pub const SAME_AS_OWNER: &str = "Same as owner";

/// Core's refusal and reject sentences with no value in them.
const SENTENCES: [&str; 13] = [
    "The wallet doesn't know the network's asset fee yet. Wait for sync to finish, then try again.",
    "The network has asset creation switched off right now. Try again later.",
    "The asset fee changed while you were reviewing. Nothing was sent. Review again.",
    "This is a watch-only wallet, so it can't create or mint assets.",
    "The wallet could not confirm it holds the owner key. Nothing was sent.",
    "The network's asset fee just changed. Nothing was spent. Try again in a minute.",
    "The network did not accept the mint. Nothing was spent. Let the wallet finish syncing, then try again.",
    "The network doesn't have this asset in a block yet. Nothing was spent. Try again after the next block.",
    WAITING_FIRST_BLOCK,
    MINT_PENDING,
    NOT_SYNCED,
    NOT_OWNED,
    MINT_CHANGED,
];

/// S-E1, around the name: another asset has this name (P6-AS9b).
pub(super) const TAKEN_ON_NETWORK: (&str, &str) = (
    "The name ",
    " already exists on the network. Nothing was spent. Pick another name and try again.",
);

/// Core's sentences around a value: `(before, after)`.
const SENTENCES_WITH_VALUE: [(&str, &str); 6] = [
    TAKEN_ON_NETWORK,
    (
        "The network's asset fee is ",
        " RTM, above this wallet's limit of 255 RTM. Nothing was sent.",
    ),
    ("Not enough RTM. You need ", " RTM for the fee."),
    ("All mints of ", " are already used. Nothing was spent."),
    ("The network did not accept this. Nothing was spent. (", ")"),
    ("All ", " mints are used."),
];

/// `m` is Core's sentence `(before, after)` around some value.
pub(super) fn is_sentence_around(m: &str, (before, after): (&str, &str)) -> bool {
    m.len() >= before.len() + after.len() && m.starts_with(before) && m.ends_with(after)
}

/// Core already said it in the words the user should read.
pub(super) fn is_core_sentence(m: &str) -> bool {
    SENTENCES.contains(&m)
        || SENTENCES_WITH_VALUE
            .iter()
            .any(|around| is_sentence_around(m, *around))
}

/// The words for a mint that was refused, at the draft or at Confirm: Core's
/// own sentence when it has one, else the send's message
/// ([`send::confirm_error_message`]). A mint that may still go through keeps
/// Core's "may still go through" text (it comes through that fallback), so
/// this never calls it failed.
#[must_use]
pub fn mint_error_message(e: &CoreError) -> String {
    match e {
        // The network's answer: Core wrote the whole sentence ("… Nothing was
        // spent. …"). The send's wrapper would say it twice.
        CoreError::BroadcastRejected { reason, fee: false } if is_core_sentence(reason) => {
            crate::i18n::tr_dyn(reason)
        }
        CoreError::Other(m) if is_core_sentence(m) => crate::i18n::tr_dyn(m),
        // Its own text is about consolidating.
        CoreError::StillSyncing => crate::i18n::tr(NOT_SYNCED).into_owned(),
        other => send::confirm_error_message(other),
    }
}

/// One asset this wallet owns, with what only a wallet query knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnedRow {
    /// Core's answer (`Core::owned_assets`).
    pub asset: OwnedAsset,
    /// The mint target is not one of this wallet's addresses.
    pub target_outside: bool,
}

impl OwnedRow {
    /// [`OwnedRow`]s from Core's list: a target outside the wallet is one
    /// that is neither the owner address nor in `own` (the wallet's
    /// addresses).
    #[must_use]
    pub fn from_core(owned: Vec<OwnedAsset>, own: &[Address]) -> Vec<Self> {
        owned
            .into_iter()
            .map(|asset| {
                let target_outside = asset.target != asset.owner && !own.contains(&asset.target);
                Self {
                    asset,
                    target_outside,
                }
            })
            .collect()
    }
}

/// The assets this wallet owns, for the Assets screens (a command-thread
/// call; `None` = a query failed, as on a locked wallet). Whether a target is
/// in this wallet is read from the addresses a new asset could be owned by
/// (the receive addresses handed out and the imported ones): Core names it
/// for a drafted mint only.
#[must_use]
pub fn fetch_owned(core: &Core, rt: &Runtime) -> Option<Vec<OwnedRow>> {
    let owned = rt.block_on(core.owned_assets()).ok()?;
    let own = if owned.iter().all(|a| a.target == a.owner) {
        Vec::new()
    } else {
        rt.block_on(core.asset_owner_choices())
            .ok()?
            .into_iter()
            .map(|c| c.address)
            .collect()
    };
    Some(OwnedRow::from_core(owned, &own))
}

/// The asset page's owner block (the screen binds it; empty = not owned).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnerView {
    /// This wallet owns the asset.
    pub shown: bool,
    /// `Minted: 1 of 10 mints (1,000 GOLD of 10,000 GOLD)`.
    pub minted: String,
    /// The owner address, whole.
    pub owner: String,
    /// [`SAME_AS_OWNER`], or the target address, whole.
    pub target: String,
    /// `Minted to XXXXXX…XXXXXX · outside this wallet`, empty for a target
    /// in this wallet.
    pub outside: String,
    /// The button: `Mint 1,000 GOLD`.
    pub mint_label: String,
    /// The button is on.
    pub mint_enabled: bool,
    /// The line under the button: why it is off, or the last refusal.
    pub line: String,
}

/// Why Mint is off, in the order Core checks (`None` = on).
#[must_use]
pub fn mint_off_reason(a: &OwnedAsset, synced: bool, verified: bool) -> Option<String> {
    if !a.created_confirmed {
        Some(crate::i18n::tr(WAITING_FIRST_BLOCK).into_owned())
    } else if a.mint_pending {
        Some(crate::i18n::tr(MINT_PENDING).into_owned())
    } else if a.mints_confirmed >= u32::from(a.max_mints) {
        Some(crate::i18n::tr_args(
            "All {} mints are used.",
            &[a.max_mints.to_string().as_str()],
        ))
    } else if !synced {
        Some(crate::i18n::tr(NOT_SYNCED).into_owned())
    } else if !verified {
        Some(crate::i18n::tr(UNVERIFIED).into_owned())
    } else {
        None
    }
}

/// The owner block for `row` (addresses in `params`' form). `busy` = a draft or a send is out (the button
/// waits, with no reason line); `refusal` = the last refused press.
#[must_use]
pub fn owner_view(
    row: &OwnedRow,
    params: &Params,
    synced: bool,
    verified: bool,
    busy: bool,
    refusal: &str,
) -> OwnerView {
    let a = &row.asset;
    let off = mint_off_reason(a, synced, verified);
    let supply = |mints: u32| group_digits(a.amount_per_mint.saturating_mul(u64::from(mints)));
    OwnerView {
        shown: true,
        minted: crate::i18n::tr_args(
            "Minted: {} of {} mints ({} {} of {} {})",
            &[
                a.mints_confirmed.to_string().as_str(),
                a.max_mints.to_string().as_str(),
                supply(a.mints_confirmed).as_str(),
                a.name.as_str(),
                supply(u32::from(a.max_mints)).as_str(),
                a.name.as_str(),
            ],
        ),
        owner: a.owner.display(params),
        target: if a.target == a.owner {
            crate::i18n::tr(SAME_AS_OWNER).into_owned()
        } else {
            a.target.display(params)
        },
        outside: if row.target_outside {
            crate::i18n::tr_args(
                "Minted to {} · outside this wallet",
                &[tools::short_address(&a.target.display(params)).as_str()],
            )
        } else {
            String::new()
        },
        mint_label: crate::i18n::tr_args(
            "Mint {} {}",
            &[&group_digits(a.amount_per_mint), &short_name(&a.name)],
        ),
        mint_enabled: off.is_none() && !busy,
        line: off.unwrap_or_else(|| refusal.to_owned()),
    }
}

/// `XXXXXX…XXXXXX · outside this wallet`.
pub(super) fn outside_text(address: &str) -> String {
    crate::i18n::tr_args(
        "{} · outside this wallet",
        &[tools::short_address(address).as_str()],
    )
}

/// A name short enough for a button at the minimum window (a name has up to
/// 128 characters): the first ten and the last six of a longer one.
fn short_name(name: &str) -> String {
    let n = name.chars().count();
    if n <= 20 {
        return name.to_owned();
    }
    let head: String = name.chars().take(10).collect();
    let tail: String = name.chars().skip(n - 6).collect();
    format!("{head}…{tail}")
}

/// What an issue sheet reviews: its words differ when the network or the
/// wallet refuses it ([`send::ReviewVm::refusal_message`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum IssueKind {
    /// A mint of an asset the wallet owns (P6-AS10).
    #[default]
    Mint,
    /// A new asset of this name (P6-AS9b).
    Create {
        /// The name, as Core drafted it.
        name: String,
    },
}

/// What the review sheet shows for an asset issue (a mint or a create): its
/// own title, rows and button instead of the send's outputs and fees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IssueSheet {
    /// The asset the press was for (a draft for another one is dropped); for
    /// a create, which has no asset yet, the press itself
    /// ([`crate::vm::asset_create::press_context`]).
    pub asset_id: String,
    /// A mint or a create.
    pub kind: IssueKind,
    /// `Mint GOLD`.
    pub title: String,
    /// `(label, value)`, in order.
    pub rows: Vec<(String, String)>,
    /// The line under the rows (empty = none).
    pub note: String,
    /// The confirm button.
    pub confirm: String,
}

impl IssueSheet {
    /// The context of a Mint press: its draft has not landed yet.
    #[must_use]
    pub fn pressed(asset_id: &str) -> Self {
        Self {
            asset_id: asset_id.to_owned(),
            ..Self::default()
        }
    }

    /// The mint review sheet: exactly what Core drafted.
    #[must_use]
    pub fn mint(d: &AssetMintDraft, params: &Params) -> Self {
        let units = format!("{} {}", group_digits(d.amount_per_mint), d.name);
        let mut rows = Vec::with_capacity(5);
        if d.target_in_wallet {
            rows.push((crate::i18n::tr("You receive").into_owned(), units));
        } else {
            rows.push((
                crate::i18n::tr("Minted to").into_owned(),
                outside_text(&d.target.display(params)),
            ));
            rows.push((crate::i18n::tr("Amount").into_owned(), units));
        }
        rows.push((
            crate::i18n::tr("Mint").into_owned(),
            crate::i18n::tr_args(
                "{} of {}",
                &[
                    d.mint_number.to_string().as_str(),
                    d.max_mints.to_string().as_str(),
                ],
            ),
        ));
        rows.push((
            crate::i18n::tr("Mint fee").into_owned(),
            format!("{} RTM", group_digits(u64::from(d.fee_rtm))),
        ));
        rows.push((
            crate::i18n::tr("Network fee").into_owned(),
            format::amount_string(d.draft.miner_fee_sats),
        ));
        Self {
            asset_id: d.asset_id.clone(),
            kind: IssueKind::Mint,
            title: crate::i18n::tr_args("Mint {}", &[d.name.as_str()]),
            rows,
            note: String::new(),
            confirm: crate::i18n::tr("Mint").into_owned(),
        }
    }
}

/// A `Core::draft_asset_mint` result for the page that asked
/// (`AppVm::apply_mint_draft` decides whether it may still open the sheet):
/// success fills the shared review sheet, a refusal shows on the page under
/// the button, or as a toast when the page is gone.
pub fn apply_mint_draft(
    app: &App,
    assets: &mut AssetsVm,
    review: &mut send::ReviewVm,
    asset_id: &str,
    page_shown: bool,
    res: Result<AssetMintDraft, CoreError>,
) {
    assets.end_send();
    match res {
        Ok(d) => {
            review.set_issue(IssueSheet::mint(&d, &assets.params()));
            review.set_draft(d.draft);
            send::sync_review(app, review);
        }
        Err(e) => {
            review.drop_issue(asset_id);
            let message = mint_error_message(&e);
            if page_shown {
                assets.set_mint_refusal(asset_id, message);
            } else {
                app.set_toast_ticks(20);
                app.invoke_toast_show(message.into());
            }
        }
    }
}

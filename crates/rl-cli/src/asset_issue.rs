//! `asset create`, `asset mint` and `asset owned` (P6-AS6; asset-create
//! spec card A6): the front-end of `Core::draft_asset_create`,
//! `Core::draft_asset_mint` and `Core::owned_assets`. The shape is `asset
//! send`'s: draft, show it, confirm (`--yes` or at the prompt), broadcast.
//! The refusals and the reject sentences are Core's (spec section 4) and
//! print as they are.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::Args;
use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetMintDraft, CoreError, Draft, OwnedAsset,
    OwnerChoice, SecretString, TargetChoice,
};
use rl_core::spv::{ScanState, spv_scan_state};
use rl_core::{Address, Params};
use serde_json::{Value, json};

use super::{
    Cli, CoreGuard, EXIT_OK, EXIT_STORE, EXIT_USAGE, ask_confirm_to, check_miner_fee,
    confirm_error_message, draft_json, drain_warning_messages, drive_to_steady, parse_timeout,
    print_draft_human, print_json_line, report_error, report_start_error, resolve_data_dir, rtm,
    start_core, unlock_wallet, v1_exit_code, vault_password,
};

/// The flags every owner command shares: the vault password, the 2FA code.
#[derive(Args, Debug)]
pub struct UnlockArgs {
    /// Vault password from a file (or `-` for stdin); one trailing line ending (LF or CR LF)
    /// is removed. Keeps the secret off the command line (`--password`
    /// stays visible in the process list). `$RL_VAULT_PASSWORD` remains
    /// the last fallback.
    #[arg(long, value_name = "PATH")]
    pub password_file: Option<PathBuf>,
    /// Vault password (or `$RL_VAULT_PASSWORD`).
    #[arg(long, hide = true, value_name = "PW")]
    pub password: Option<String>,
    /// Two-Factor Authentication (2FA) code from your authenticator app, for a
    /// wallet with 2FA on (else `$RL_2FA_CODE`, else asked
    /// at a terminal). Ignored by a wallet without it.
    #[arg(long, value_name = "CODE")]
    pub code: Option<String>,
}

#[derive(Args, Debug)]
pub struct AssetCreateArgs {
    /// The asset's name: 3 to 128 characters, A-Z, 0-9, dot, underscore.
    /// It can never be changed.
    #[arg(long, value_name = "NAME")]
    pub name: String,
    /// Decimals, 0 to 8. They can never be changed.
    #[arg(long, value_name = "N")]
    pub decimals: u8,
    /// Whole tokens per mint (1 to 21,000,000,000): every mint makes
    /// exactly this many.
    #[arg(long, value_name = "AMOUNT")]
    pub amount_per_mint: u64,
    /// Number of mints, 1 to 65535. It cannot be raised later. Maximum
    /// supply = amount per mint × number of mints.
    #[arg(long, value_name = "N")]
    pub mints: u32,
    /// Let the owner change these settings in a later version.
    #[arg(long)]
    pub updatable: bool,
    /// IPFS hash (the asset's reference hash), up to 128 characters.
    #[arg(
        long,
        alias = "reference-hash",
        value_name = "HASH",
        default_value = ""
    )]
    pub ipfs_hash: String,
    /// The owner: an address of this wallet (or an imported one), or `new`
    /// for a new receive address. The owner signs every mint. Default:
    /// this wallet's first address.
    #[arg(long, value_name = "ADDR|new")]
    pub owner: Option<String>,
    /// Where each mint's tokens are sent. Default: the owner address. An
    /// address outside this wallet is allowed; its tokens belong to
    /// whoever holds it.
    #[arg(long, value_name = "ADDR")]
    pub mint_to: Option<String>,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    #[command(flatten)]
    pub unlock: UnlockArgs,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AssetMintArgs {
    /// The asset id (the creating txid, 64 hex chars; see `asset owned`).
    #[arg(value_name = "ID")]
    pub id: String,
    /// How long the sync before the mint may take (a mint needs the
    /// asset's current supply).
    #[arg(long, value_name = "DUR", value_parser = parse_timeout, default_value = "3m")]
    pub timeout: Duration,
    /// Allow a draft whose miner fee exceeds the 1 RTM (100000000 sat)
    /// sanity bound (finding 005).
    #[arg(long)]
    pub allow_high_fee: bool,
    #[command(flatten)]
    pub unlock: UnlockArgs,
    /// Confirm and broadcast immediately (no prompt).
    #[arg(long)]
    pub yes: bool,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug)]
pub struct AssetOwnedArgs {
    #[command(flatten)]
    pub unlock: UnlockArgs,
    /// Strict JSON output.
    #[arg(long)]
    pub json: bool,
}

/// The review line for an address outside this wallet (spec section 4,
/// the GUI's popup body).
const OUTSIDE_NOTE: &str = "Tokens minted to an address outside this wallet belong to whoever \
     holds that address. This wallet can't see or move them.";
/// The create review's note (spec section 4).
const CREATE_NOTE: &str =
    "The creation fee is not refundable. The name and decimals can never be changed.";
/// The warning under an imported owner (spec section 4).
const IMPORTED_OWNER_NOTE: &str = "This address was imported, so your recovery phrase can't \
     restore it. Keep the private key you imported: without it, no one can mint this asset.";

/// Open the wallet unlocked: the checks, the live driver (the broadcaster)
/// and the unlock every command here starts with. `Err` carries the exit
/// code of an error already reported.
fn open_unlocked(cli: &Cli, a: &UnlockArgs, json: bool) -> Result<(CoreGuard, SecretString), i32> {
    let data_dir =
        resolve_data_dir(&cli.data_dir).map_err(|m| report_error(&m, json, EXIT_USAGE))?;
    let password = vault_password(a.password.as_deref(), a.password_file.as_deref())
        .map_err(|m| report_error(&m, json, EXIT_USAGE))?;
    let (core, driver) = start_core(
        &data_dir,
        cli.network,
        false,
        None,
        cli.socks5.as_deref(),
        cli.connect.clone(),
    )
    .map_err(|e| report_start_error(&e, json, v1_exit_code(&e)))?;
    let guard = CoreGuard::new(core, driver).map_err(|m| report_error(&m, json, EXIT_STORE))?;
    unlock_wallet(&guard, password.clone(), a.code.as_deref(), json)?;
    Ok((guard, password))
}

/// A create's or mint's refusal in words. A peer's reject arrives as the
/// spec's own sentence (S-E1 to S-E6, "Nothing was spent" included), so
/// it prints as it is: one peer spoke first, not "two network peers".
fn issue_error_message(e: &CoreError) -> String {
    match e {
        CoreError::BroadcastRejected { reason, .. } => reason.clone(),
        _ => confirm_error_message(e),
    }
}

/// The confirm both flows share: `--yes` or the prompt, the broadcast, the
/// result. `asset` is the JSON `asset` object, `asset_id` the id a create
/// only has once it is signed (the creating txid).
#[allow(clippy::too_many_arguments)]
fn confirm_and_report(
    guard: &CoreGuard,
    draft: &Draft,
    asset: Value,
    params: &Params,
    password: SecretString,
    yes: bool,
    json: bool,
    create: bool,
) -> i32 {
    let action = if create { "create" } else { "mint" };
    if !yes && !ask_confirm_to(action, json) {
        if json {
            print_json_line(&json!({
                "ok": true,
                "draft": draft_json(draft, params),
                "asset": asset,
                "confirmed": false,
            }));
        } else {
            println!("not confirmed (pass --yes to confirm non-interactively)");
        }
        return EXIT_OK;
    }
    let mut events = guard.run(|c, _rt| c.subscribe()).ok();
    match guard
        .run(|c, rt| rt.block_on(c.confirm(draft.id, password)))
        .flatten()
    {
        Ok(txid) => {
            let warnings = events
                .as_mut()
                .map(drain_warning_messages)
                .unwrap_or_default();
            let txid = txid.to_string();
            if json {
                let mut out = json!({
                    "ok": true,
                    "draft": draft_json(draft, params),
                    "asset": asset,
                    "confirmed": true,
                    "txid": txid,
                });
                if create {
                    out["asset"]["asset_id"] = json!(txid);
                }
                if !warnings.is_empty() {
                    out["warnings"] = json!(warnings);
                }
                print_json_line(&out);
            } else {
                println!("broadcast: {txid}");
                if create {
                    println!("asset id:  {txid}");
                }
                for w in &warnings {
                    println!("{w}");
                }
            }
            EXIT_OK
        }
        Err(e) => report_error(&issue_error_message(&e), json, v1_exit_code(&e)),
    }
}

/// Whole units, grouped (`1,000`).
fn units(n: u64) -> String {
    rl_core::amount::group_digits(n)
}

/// `amount × mints` in whole units (at most 21,000,000,000 × 65535, well
/// inside u64).
fn supply(amount_per_mint: u64, mints: u64) -> u64 {
    amount_per_mint.saturating_mul(mints)
}

/// The label in front of an address: `{label} · {address}`.
fn labelled(label: Option<&str>, address: &Address, params: &Params) -> String {
    match label {
        Some(l) => format!("{l} · {}", address.display(params)),
        None => address.display(params),
    }
}

/// `address`, or `address · outside this wallet`.
fn target_text(address: &Address, in_wallet: bool, params: &Params) -> String {
    let a = address.display(params);
    if in_wallet {
        a
    } else {
        format!("{a} · outside this wallet")
    }
}

/// The fee rows both reviews end with.
fn print_fee_rows(what: &str, fee_rtm: u32, draft: &Draft) {
    let special = draft.special_fee_sats.unwrap_or(0);
    println!("  {what:<17}{fee_rtm} RTM");
    println!("  Network fee:     {} RTM", rtm(draft.miner_fee_sats));
    println!(
        "  Total:           {} RTM",
        rtm(special.saturating_add(draft.miner_fee_sats))
    );
}

fn print_create_review(d: &AssetCreateDraft, params: &Params) {
    let mints = u64::from(d.max_mints);
    println!("Create {}", d.name);
    println!("  Name:            {}", d.name);
    println!("  Decimals:        {}", d.decimals);
    println!("  Amount per mint: {}", units(d.amount_per_mint));
    println!("  Number of mints: {}", units(mints));
    println!(
        "  Maximum supply:  {} × {} mints = {} {}",
        units(d.amount_per_mint),
        units(mints),
        units(supply(d.amount_per_mint, mints)),
        d.name
    );
    println!(
        "  Changes later:   {}",
        if d.updatable {
            "Allowed"
        } else {
            "Not allowed"
        }
    );
    if !d.reference_hash.is_empty() {
        println!("  IPFS hash:       {}", d.reference_hash);
    }
    println!(
        "  Owner:           {}",
        labelled(d.owner_label.as_deref(), &d.owner, params)
    );
    if d.owner_imported {
        println!("    {IMPORTED_OWNER_NOTE}");
    }
    if d.target == d.owner {
        println!("  Mint to:         Same as owner");
    } else {
        println!(
            "  Mint to:         {}",
            target_text(&d.target, d.target_in_wallet, params)
        );
    }
    if !d.target_in_wallet {
        println!("    {OUTSIDE_NOTE}");
    }
    print_fee_rows("Creation fee:", d.fee_rtm, &d.draft);
    println!("  {CREATE_NOTE}");
}

fn create_json(d: &AssetCreateDraft, params: &Params) -> Value {
    json!({
        "name": d.name,
        "decimals": d.decimals,
        "amount_per_mint": d.amount_per_mint,
        "max_mints": d.max_mints,
        "max_supply": supply(d.amount_per_mint, u64::from(d.max_mints)),
        "updatable": d.updatable,
        "ipfs_hash": d.reference_hash,
        "owner": d.owner.display(params),
        "owner_label": d.owner_label,
        "owner_imported": d.owner_imported,
        "target": d.target.display(params),
        "target_in_wallet": d.target_in_wallet,
        "fee_rtm": d.fee_rtm,
    })
}

/// `asset create`: draft the creating transaction, show the review (fee,
/// maximum supply, owner, mint target), confirm and broadcast it.
pub(super) fn cmd_asset_create(cli: &Cli, a: &AssetCreateArgs) -> i32 {
    let params = Params::for_chain(cli.network.chain());
    let (guard, password) = match open_unlocked(cli, &a.unlock, a.json) {
        Ok(x) => x,
        Err(code) => return code,
    };
    // The picker's rows: the default owner is the first (receive index 0;
    // an imported-keys-only wallet: its first imported address), and the
    // review names the owner as the picker does.
    let rows = match guard
        .run(|c, rt| rt.block_on(c.asset_owner_choices()))
        .flatten()
    {
        Ok(rows) => rows,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    let owner = match (a.owner.as_deref(), rows.first()) {
        (Some("new"), _) | (None, None) => OwnerChoice::New,
        (Some(addr), _) => OwnerChoice::Address(addr.to_string()),
        (None, Some(first)) => OwnerChoice::Address(first.address.display(&params)),
    };
    let req = AssetCreateRequest {
        name: a.name.clone(),
        decimals: a.decimals,
        amount_per_mint: a.amount_per_mint,
        max_mints: a.mints,
        updatable: a.updatable,
        reference_hash: a.ipfs_hash.clone(),
        owner,
        target: match &a.mint_to {
            Some(addr) => TargetChoice::Address(addr.clone()),
            None => TargetChoice::SameAsOwner,
        },
    };
    let mut d = match guard
        .run(|c, rt| rt.block_on(c.draft_asset_create(req)))
        .flatten()
    {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if d.owner_label.is_none() {
        d.owner_label = rows
            .into_iter()
            .find(|r| r.address == d.owner)
            .and_then(|r| r.label);
    }
    if let Err(m) = check_miner_fee(&d.draft, a.allow_high_fee) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    if !a.json {
        print_create_review(&d, &params);
        print_draft_human(&d.draft, &params);
    }
    let asset = create_json(&d, &params);
    confirm_and_report(
        &guard, &d.draft, asset, &params, password, a.yes, a.json, true,
    )
}

fn print_mint_review(d: &AssetMintDraft, params: &Params) {
    let amount = format!("{} {}", units(d.amount_per_mint), d.name);
    println!("Mint {}", d.name);
    if d.target_in_wallet {
        println!("  You receive:     {amount}");
        println!(
            "  Mint to:         {}",
            target_text(&d.target, true, params)
        );
    } else {
        println!(
            "  Minted to:       {}",
            target_text(&d.target, false, params)
        );
        println!("  Amount:          {amount}");
    }
    println!("  Mint:            {} of {}", d.mint_number, d.max_mints);
    print_fee_rows("Mint fee:", d.fee_rtm, &d.draft);
}

fn mint_json(d: &AssetMintDraft, params: &Params) -> Value {
    json!({
        "asset_id": d.asset_id,
        "name": d.name,
        "decimals": d.decimals,
        "amount_per_mint": d.amount_per_mint,
        "mint_number": d.mint_number,
        "max_mints": d.max_mints,
        "owner": d.owner.display(params),
        "owner_label": d.owner_label,
        "owner_imported": d.owner_imported,
        "target": d.target.display(params),
        "target_in_wallet": d.target_in_wallet,
        "fee_rtm": d.fee_rtm,
    })
}

/// A mint signs the asset's current supply, so the wallet syncs to the tip
/// first and waits for the scan to settle there (the rule the draft
/// checks: A5 review C2). A scan that does not settle in time is left to
/// the draft, which says so.
fn sync_for_mint(guard: &CoreGuard, timeout: Duration, json: bool) -> Result<(), i32> {
    let started = Instant::now();
    match drive_to_steady(guard, json, Some(timeout), false) {
        EXIT_OK => {}
        code => return Err(code),
    }
    while spv_scan_state() != Some(ScanState::Settled) && started.elapsed() < timeout {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(driver) = guard.driver() {
            driver.steady_round(Some(started + timeout));
        }
    }
    Ok(())
}

/// `asset mint <id>`: sync, draft the next mint, show the review (what is
/// minted, mint n of N, the target, the fee), confirm and broadcast it.
pub(super) fn cmd_asset_mint(cli: &Cli, a: &AssetMintArgs) -> i32 {
    let params = Params::for_chain(cli.network.chain());
    let (guard, password) = match open_unlocked(cli, &a.unlock, a.json) {
        Ok(x) => x,
        Err(code) => return code,
    };
    if let Err(code) = sync_for_mint(&guard, a.timeout, a.json) {
        return code;
    }
    let d = match guard
        .run(|c, rt| rt.block_on(c.draft_asset_mint(&a.id)))
        .flatten()
    {
        Ok(d) => d,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if let Err(m) = check_miner_fee(&d.draft, a.allow_high_fee) {
        return report_error(&m, a.json, EXIT_USAGE);
    }
    if !a.json {
        print_mint_review(&d, &params);
        print_draft_human(&d.draft, &params);
    }
    let asset = mint_json(&d, &params);
    confirm_and_report(
        &guard, &d.draft, asset, &params, password, a.yes, a.json, false,
    )
}

/// The state words after an owned asset's line (spec section 4's badge and
/// disabled reasons); `None` when it can be minted now.
fn owned_state(a: &OwnedAsset) -> Option<String> {
    if !a.created_confirmed {
        Some("Waiting for the first block".to_string())
    } else if a.mint_pending {
        Some("A mint is waiting for a block.".to_string())
    } else if a.mints_confirmed >= u32::from(a.max_mints) {
        Some(format!("All {} mints are used.", a.max_mints))
    } else {
        None
    }
}

/// `NAME  id  Minted: n of N mints (x NAME of y NAME)  state`.
fn owned_line(a: &OwnedAsset) -> String {
    let line = format!(
        "{}  {}  Minted: {} of {} mints ({} {} of {} {})",
        a.name,
        a.asset_id,
        a.mints_confirmed,
        a.max_mints,
        units(supply(a.amount_per_mint, u64::from(a.mints_confirmed))),
        a.name,
        units(supply(a.amount_per_mint, u64::from(a.max_mints))),
        a.name
    );
    match owned_state(a) {
        Some(s) => format!("{line}  {s}"),
        None => line,
    }
}

fn owned_json(a: &OwnedAsset, params: &Params) -> Value {
    json!({
        "asset_id": a.asset_id,
        "name": a.name,
        "decimals": a.decimals,
        "updatable": a.updatable,
        "amount_per_mint": a.amount_per_mint,
        "max_mints": a.max_mints,
        "mints_confirmed": a.mints_confirmed,
        "mint_pending": a.mint_pending,
        "created_confirmed": a.created_confirmed,
        "supply": supply(a.amount_per_mint, u64::from(a.mints_confirmed)),
        "max_supply": supply(a.amount_per_mint, u64::from(a.max_mints)),
        "ipfs_hash": a.reference_hash,
        "owner": a.owner.display(params),
        "target": a.target.display(params),
        "state": owned_state(a),
    })
}

/// `asset owned`: the assets this wallet can mint, from the wallet's own
/// ledger (run `sync` first for the latest counts). Owning means signing,
/// so it needs the unlocked wallet.
pub(super) fn cmd_asset_owned(cli: &Cli, a: &AssetOwnedArgs) -> i32 {
    let params = Params::for_chain(cli.network.chain());
    let (guard, _password) = match open_unlocked(cli, &a.unlock, a.json) {
        Ok(x) => x,
        Err(code) => return code,
    };
    let owned = match guard.run(|c, rt| rt.block_on(c.owned_assets())).flatten() {
        Ok(list) => list,
        Err(e) => return report_error(&e.to_string(), a.json, v1_exit_code(&e)),
    };
    if a.json {
        print_json_line(&json!({
            "ok": true,
            "assets": owned.iter().map(|x| owned_json(x, &params)).collect::<Vec<_>>(),
        }));
    } else if owned.is_empty() {
        println!("no owned assets");
    } else {
        for x in &owned {
            println!("{}", owned_line(x));
        }
    }
    EXIT_OK
}

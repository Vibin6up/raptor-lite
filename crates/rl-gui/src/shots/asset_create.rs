//! The create-asset form and its review sheet (spec A9; P6-AS9a, P6-AS9b).
//!
//! * `asset-create`: the form as it opens — the fields empty, the owner
//!   picker's rows (two wallet keys from the shot's door), the Mint-to box on
//!   its default, the toggle off.
//! * `asset-create-review`: the sheet Review opens from a draft — the spec's
//!   rows, its note, `Create asset`.
//!
//! Offline world: the door stands in for Core (no harness, no submission).
//! The runner renders both at the default and the 480x360 minimum sizes.

use std::rc::Rc;
use std::sync::Arc;

use rl_core::api::{
    AssetCreateDraft, AssetCreateRequest, AssetOwnerChoice, CoreError, Draft, DraftId,
};
use rl_core::asset_names::NameStatus;
use rl_core::{Address, Params};
use rl_gui::vm::asset_create::AssetCreateDoor;
use rl_gui::vm::router::Screen;
use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};

/// The repo's mainnet test vectors.
const ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";
const IMPORTED: &str = "R9ToqQZmi4Xrqxc8sPENoEL6keJAUrARpy";

fn choice(address: &str, label: &str, imported: bool) -> Option<AssetOwnerChoice> {
    let address = Address::parse(address, &Params::MAINNET).ok()?;
    Some(AssetOwnerChoice {
        address,
        label: Some(label.to_owned()),
        first: label == "Your first address",
        imported,
    })
}

/// The shot's wallet: the first key plus an imported one (the picker's row
/// shape: `label · short`).
fn shot_choices() -> Option<Vec<AssetOwnerChoice>> {
    Some(vec![
        choice(ADDR, "Your first address", false)?,
        choice(IMPORTED, "Backup wallet", true)?,
    ])
}

/// What Core drafts for the shot's request (the owner is the first key).
fn shot_draft(req: AssetCreateRequest) -> Option<AssetCreateDraft> {
    let owner = Address::parse(ADDR, &Params::MAINNET).ok()?;
    Some(AssetCreateDraft {
        draft: Draft {
            id: DraftId(1),
            inputs: Vec::new(),
            outputs: Vec::new(),
            miner_fee_sats: 1_234,
            special_fee_sats: Some(10_000_000_000),
            size_bytes: 400,
            warnings: Vec::new(),
            change_index: None,
            asset_change_index: None,
        },
        name: req.name,
        decimals: req.decimals,
        amount_per_mint: req.amount_per_mint,
        max_mints: u16::try_from(req.max_mints).ok()?,
        updatable: req.updatable,
        reference_hash: req.reference_hash,
        target: owner.clone(),
        target_in_wallet: true,
        owner,
        owner_label: Some("Your first address".to_owned()),
        owner_imported: false,
        fee_rtm: 100,
    })
}

/// The form's door for the shots: the rows land, the name looks free, and
/// Review's draft comes back at once.
struct ShotDoor;

impl AssetCreateDoor for ShotDoor {
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    ) {
        done(shot_choices().ok_or_else(|| {
            CoreError::Other("the address vector of the shot did not parse".to_owned())
        }));
    }

    fn draft(
        &self,
        req: AssetCreateRequest,
        done: Box<dyn FnOnce(Result<AssetCreateDraft, CoreError>) + Send + 'static>,
    ) {
        done(
            shot_draft(req)
                .ok_or_else(|| CoreError::Other("the draft of the shot did not build".to_owned())),
        );
    }

    fn name_check_enabled(&self, done: Box<dyn FnOnce(bool) + Send + 'static>) {
        done(true);
    }

    fn names_refresh(&self, done: Box<dyn FnOnce() + Send + 'static>) {
        done();
    }

    fn name_status(
        &self,
        _name: String,
        ask_explorer: bool,
        done: Box<dyn FnOnce(NameStatus) + Send + 'static>,
    ) {
        done(if ask_explorer {
            NameStatus::Free
        } else {
            NameStatus::Unknown
        });
    }

    fn set_name_check(
        &self,
        _on: bool,
        done: Box<dyn FnOnce(Result<(), CoreError>) + Send + 'static>,
    ) {
        done(Ok(()));
    }

    fn stop_explorer(&self) {}
}

/// The form, opened by the `Create asset` button's own route change.
fn open_form(ctx: &mut super::ShotCtx) -> Result<(), super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Assets)?;
    ctx.set_asset_create_door(Arc::new(ShotDoor))?;
    ctx.active_world()
        .vm()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .create_asset_requested();
    ctx.pump_ticks(20);
    Ok(())
}

/// Fill the form the way its boxes do.
fn fill(
    ctx: &super::ShotCtx,
    [name, decimals, amount, mints]: [&str; 4],
) -> Result<(), super::ShotError> {
    let vm = ctx.active_world().vm()?;
    let mut v = vm.lock().unwrap_or_else(|p| p.into_inner());
    v.asset_create_name_edited(name);
    v.asset_create_decimals_edited(decimals);
    v.asset_create_amount_edited(amount);
    v.asset_create_mints_edited(mints);
    Ok(())
}

/// Render the create form at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    open_form(ctx)?;
    ctx.draw(window, dark, width, height)
}

/// Render the create's review sheet at `(width, height)` in `dark` mode. The
/// sheet is cancelled and the form emptied after the draw, so the next scene
/// finds both as they were.
pub fn render_review(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    open_form(ctx)?;
    fill(ctx, ["RAPTORS.GOLD", "2", "1000", "10"])?;
    ctx.active_world()
        .vm()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .asset_create_review_requested();
    ctx.pump_ticks(20);
    let route = ctx
        .active_world()
        .vm()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .route();
    if route != Screen::SendReview {
        return Err(
            format!("asset-create-review: Review opened no sheet (route {route:?})").into(),
        );
    }
    let pixels = ctx.draw(window, dark, width, height)?;
    let app = ctx.active_world().app()?.clone();
    app.global::<rl_gui::SendReview>().invoke_cancel_pressed();
    ctx.pump_ticks(5);
    fill(ctx, ["", "", "", ""])?;
    Ok(pixels)
}

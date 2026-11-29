//! The create-asset form (spec A9 first half, P6-AS9a) — the default form:
//! the fields empty, the owner picker's rows (two wallet keys from the
//! shot's door), the Mint-to box on its default, the toggle off. Offline
//! world: the door stands in for Core (no harness, no submission). The
//! runner renders it at the default and the 480x360 minimum sizes.

use std::rc::Rc;
use std::sync::Arc;

use rl_core::api::{AssetCreateRequest, AssetOwnerChoice, CoreError};
use rl_core::{Address, Params};
use rl_gui::vm::asset_create::AssetCreateDoor;
use rl_gui::vm::router::Screen;
use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};

/// The repo's mainnet test vector.
const ADDR: &str = "R9vME8mUyeranLhysQr1Yzpqj5taHW4Ubu";

fn choice(label: &str, imported: bool) -> Option<AssetOwnerChoice> {
    let address = Address::parse(ADDR, &Params::MAINNET).ok()?;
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
        choice("Your first address", false)?,
        choice("Backup wallet", true)?,
    ])
}

/// The form's door for the shot: the rows land; the shot never submits, so
/// a draft attempt refuses.
struct ShotDoor;

impl AssetCreateDoor for ShotDoor {
    fn owner_choices(
        &self,
        done: Box<dyn FnOnce(Result<Vec<AssetOwnerChoice>, CoreError>) + Send + 'static>,
    ) {
        match shot_choices() {
            Some(rows) => done(Ok(rows)),
            None => done(Err(CoreError::Other(
                "the shot's address vector did not parse".to_owned(),
            ))),
        }
    }

    fn draft(
        &self,
        _req: AssetCreateRequest,
        done: Box<dyn FnOnce(Result<rl_core::api::AssetCreateDraft, CoreError>) + Send + 'static>,
    ) {
        done(Err(CoreError::Other(
            "the shot never submits the form".to_owned(),
        )));
    }
}

/// Render the create form at `(width, height)` in `dark` mode.
pub fn render(
    ctx: &mut super::ShotCtx,
    window: &Rc<MinimalSoftwareWindow>,
    dark: bool,
    width: u32,
    height: u32,
) -> Result<Vec<PremultipliedRgbaColor>, super::ShotError> {
    ctx.use_mainnet()?;
    ctx.stage_home()?;
    ctx.rail(Screen::Assets)?;
    ctx.set_asset_create_door(Arc::new(ShotDoor))?;
    // The `Create asset` button's own route change (card item 1).
    ctx.active_world()
        .vm()?
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .create_asset_requested();
    ctx.pump_ticks(20);
    ctx.draw(window, dark, width, height)
}

//! Slint build wiring (P0-01 stub started it; P5-B0-2 adds the cookbook module).
//!
//! `slint::include_modules!()` includes exactly one generated file — the one produced by
//! the LAST `slint_build::compile_with_config` call (each call sets `SLINT_INCLUDE_GENERATED`).
//! We compile `ui/app.slint` first (its imports stay tracked as build deps), then
//! `ui/cookbook/all.slint`, and then `ui/components/hosts.slint` (P5-B0-4), which
//! re-exports `App`, `Theme`, all twenty-five cookbook patterns, the kit 1 components
//! and its test host windows — one generated module carrying everything (PLAN §7.5).
//!
//! Debug info is always emitted: the `i-slint-backend-testing` element search
//! (`find_by_element_id`, `find_by_accessible_label`, `find_by_element_type_name`) needs
//! it — without it every find silently yields nothing — and slint-build names the testing
//! backend the primary consumer (PLAN §7: every screen ships headless UI tests). It is a
//! few KB of type-name/id strings per module. build.rs may only call slint_build (PLAN
//! §9.6), so this is a constant, not a release/debug switch.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = || slint_build::CompilerConfiguration::new().with_debug_info(true);
    slint_build::compile_with_config("ui/app.slint", config())?;
    slint_build::compile_with_config("ui/cookbook/all.slint", config())?;
    slint_build::compile_with_config("ui/components/hosts.slint", config())?;
    Ok(())
}

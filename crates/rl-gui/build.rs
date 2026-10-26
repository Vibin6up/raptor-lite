//! Slint build wiring (P0-01 stub): compiles ui/*.slint into the crate.
//! The UI itself lands in Phase 5 (PLAN §7); P5-B0 owns the cookbook and kit.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    slint_build::compile("ui/app.slint")?;
    Ok(())
}

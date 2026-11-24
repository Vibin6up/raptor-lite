//! One integration-test binary for rl-electrum (P6-E1e): every
//! integration test lives here as a module, so the crate links one
//! dependency graph instead of one per file. All three suites are
//! scripted-server / offline — none needs the live harness, re-runs
//! itself, or sets process-wide state, so all of them merged here.

mod electrum_bounds;
mod electrum_client;
mod proof;
mod proof_vectors;
mod tls_pinning;

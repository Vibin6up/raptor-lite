//! One integration-test binary for rl-store (P6-E1e): the migration and
//! vault suites live here as modules. The backup suite stays a separate
//! binary because it re-runs itself as a child process.

mod migrations;
mod second_factor;
mod secrets_at_rest;
mod vault;

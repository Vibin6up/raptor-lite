//! Fuzz target: `sml` — `SmlState::deserialize` on ARBITRARY bytes
//! (finding 017 item 3): the snapshot state is a blob off disk, and a
//! corrupt snapshot must be a typed error, never a panic.
//!
//! Invariant: deserialize is total — a typed error or a state, never a
//! panic; and a deserialized state re-serializes to a form that
//! deserializes to the same state (the serialization round-trips).
#![no_main]

use libfuzzer_sys::fuzz_target;
use rl_spv::sml::SmlState;

fuzz_target!(|data: &[u8]| {
    match SmlState::deserialize(data) {
        Ok(s) => {
            let wire = s.serialize();
            let again = SmlState::deserialize(&wire)
                .expect("the serialized state must deserialize");
            assert_eq!(again.serialize(), wire, "serialization round-trip");
        }
        Err(_) => {} // typed rejection: truncated / corrupt / unknown version
    }
});

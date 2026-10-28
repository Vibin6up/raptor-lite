//! Spork messages (spec 07): `getsporks` and `spork`.

use rl_primitives::encoding::{Decodable, DecodeError, Decoder, Encodable, EncodeError, Encoder};

/// `spork` payload (Core `CSporkMessage`): i32 spork ID + i64 value +
/// i64 time signed + varstr signature (BLS sig over "SporkMessage" \| id \|
/// value \| time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spork {
    /// Spork identifier (e.g. 10001 SPORK_1).
    pub spork_id: i32,
    /// Activation value (unix time, or -1 when inactive).
    pub value: i64,
    /// Unix time the message was signed.
    pub time_signed: i64,
    /// Signature bytes (variable length; 96 for current BLS).
    pub signature: Vec<u8>,
}

impl Encodable for Spork {
    fn encode(&self, e: &mut Encoder) -> Result<(), EncodeError> {
        e.i32(self.spork_id);
        e.i64(self.value);
        e.i64(self.time_signed);
        e.var_bytes(&self.signature);
        Ok(())
    }
}

impl Decodable for Spork {
    fn decode(d: &mut Decoder) -> Result<Self, DecodeError> {
        let spork_id = d.i32()?;
        let value = d.i64()?;
        let time_signed = d.i64()?;
        let signature = d.var_bytes()?;
        Ok(Self {
            spork_id,
            value,
            time_signed,
            signature,
        })
    }
}

/// `getsporks` — empty payload; requests the peer's active spork values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GetSporks;

impl Encodable for GetSporks {
    fn encode(&self, _e: &mut Encoder) -> Result<(), EncodeError> {
        Ok(())
    }
}

impl Decodable for GetSporks {
    fn decode(_d: &mut Decoder) -> Result<Self, DecodeError> {
        Ok(Self)
    }
}

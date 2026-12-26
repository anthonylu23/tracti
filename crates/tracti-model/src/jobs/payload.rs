//! Bounded binary chunks use standard padded base64 in JSON.
use super::MAX_CHUNK_BYTES;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Deserializer, Serializer, de::Error};

pub(super) fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(data))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    decode(deserializer, MAX_CHUNK_BYTES as usize)
}

pub(super) fn inventory<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    decode(deserializer, super::INVENTORY_PAGE_BYTES)
}

fn decode<'de, D: Deserializer<'de>>(deserializer: D, limit: usize) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(deserializer)?;
    if text.len() > limit.div_ceil(3) * 4 {
        return Err(D::Error::custom("oversized chunk"));
    }
    let data = STANDARD
        .decode(text)
        .map_err(|_| D::Error::custom("invalid base64"))?;
    if data.len() > limit {
        return Err(D::Error::custom("oversized chunk"));
    }
    Ok(data)
}

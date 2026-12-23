use serde::{Deserialize, Serialize};

/// An image attached to a user message or tool output on the wire.
/// `data` is base64-encoded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputImage {
    pub media_type: String,
    pub data: String,
}

impl InputImage {
    pub fn from_bytes(media_type: &str, bytes: &[u8]) -> Self {
        use base64::Engine;
        Self {
            media_type: media_type.to_string(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        }
    }
}

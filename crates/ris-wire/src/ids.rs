use serde::{Deserialize, Deserializer, Serialize, de};
use std::fmt;
use std::str::FromStr;

/// Error returned when parsing or deserializing an invalid [`SessionId`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSessionIdError {
    reason: String,
}

impl InvalidSessionIdError {
    fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl fmt::Display for InvalidSessionIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid session id: {}", self.reason)
    }
}

impl std::error::Error for InvalidSessionIdError {}

/// Maximum allowed byte length for a [`SessionId`].
pub const MAX_SESSION_ID_LEN: usize = 128;

/// Validated session identifier.
///
/// Guarantees: non-empty, at most 128 ASCII bytes, starts with an ASCII
/// alphanumeric character, and contains only `[A-Za-z0-9_-]`. This prevents
/// path traversal, dotfiles, and filesystem separator injection.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn new() -> Self {
        Self(format!("sess_{}", uuid::Uuid::new_v4().simple()))
    }

    pub fn parse(s: impl AsRef<str>) -> Result<Self, InvalidSessionIdError> {
        let s = s.as_ref();
        if s.is_empty() {
            return Err(InvalidSessionIdError::new("must not be empty"));
        }
        if s.len() > MAX_SESSION_ID_LEN {
            return Err(InvalidSessionIdError::new(format!(
                "length {} exceeds maximum {}",
                s.len(),
                MAX_SESSION_ID_LEN
            )));
        }
        let mut bytes = s.bytes();
        let first = bytes.next().unwrap_or(0);
        if !first.is_ascii_alphanumeric() {
            return Err(InvalidSessionIdError::new(
                "must start with an ASCII alphanumeric character",
            ));
        }
        if !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(InvalidSessionIdError::new(
                "may only contain ASCII alphanumeric characters, '_' or '-'",
            ));
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Short form for display (first 8 characters of the unique part).
    pub fn short(&self) -> String {
        let s = self.0.as_str();
        let tail = s.split_once('_').map(|(_, r)| r).unwrap_or(s);
        tail.chars().take(8).collect()
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for SessionId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for SessionId {
    type Err = InvalidSessionIdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for SessionId {
    type Error = InvalidSessionIdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(s)
    }
}

impl TryFrom<&str> for SessionId {
    type Error = InvalidSessionIdError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::parse(s)
    }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(de::Error::custom)
    }
}

macro_rules! id_type {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new() -> Self {
                Self(format!("{}_{}", $prefix, uuid::Uuid::new_v4().simple()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            /// Short form for display (first 8 characters of the unique part).
            pub fn short(&self) -> String {
                let s = self.0.as_str();
                let tail = s.split_once('_').map(|(_, r)| r).unwrap_or(s);
                tail.chars().take(8).collect()
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<String> for $name {
            fn from(s: String) -> Self {
                Self(s)
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                Self(s.to_string())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl FromStr for $name {
            type Err = std::convert::Infallible;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Ok(Self(s.to_string()))
            }
        }
    };
}

id_type!(TurnId, "turn");
id_type!(ItemId, "item");
id_type!(EntryId, "ent");
id_type!(RequestId, "req");
id_type!(QueueId, "q");
id_type!(CallId, "call");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_prefixed_ids() {
        let a = SessionId::new();
        let b = SessionId::new();
        assert_ne!(a, b);
        assert!(a.as_str().starts_with("sess_"));
        assert_eq!(a.short().len(), 8);
        let round: SessionId = serde_json::to_string(&a)
            .unwrap()
            .trim_matches('"')
            .parse()
            .unwrap();
        assert_eq!(a, round);
    }

    #[test]
    fn rejects_invalid_session_ids_in_parse_and_serde() {
        let bad = [
            "",
            ".",
            "..",
            "../outside",
            "sess/child",
            "sess\\child",
            ".hidden",
            "-leading-dash",
            "sess id",
            "sess\0null",
            "sess..dot",
        ];
        for raw in bad {
            assert!(
                SessionId::parse(raw).is_err(),
                "expected parse to reject {raw:?}"
            );
            let json = serde_json::to_string(raw).unwrap();
            assert!(
                serde_json::from_str::<SessionId>(&json).is_err(),
                "expected serde to reject {raw:?}"
            );
        }
        let too_long = "a".repeat(MAX_SESSION_ID_LEN + 1);
        assert!(SessionId::parse(&too_long).is_err());

        // Valid forms
        assert!(SessionId::parse("sess_abc123-XYZ").is_ok());
        assert!(SessionId::parse("s1").is_ok());
    }
}

//! Opaque transport endpoint addresses (`scheme://target` or bare legacy path).
//!
//! Wire-compatible mirror of `anix-transport::Endpoint` so `anix-hive` compiles standalone
//! across macOS, Linux, and Windows without requiring a local `anix-core` checkout.

use alloc::string::String;
use core::fmt;

use serde::{Deserialize, Serialize};

/// Opaque address identifying a mailbox, gateway, or transport peer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Endpoint(pub String);

impl Endpoint {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Return the URI scheme if present (e.g. `"maildir"`, `"hive"`, `"http"`).
    /// Windows drive paths like `C:\foo` contain `:` without `://`, so they cleanly return `None`.
    pub fn scheme(&self) -> Option<&str> {
        self.0.split_once("://").map(|(scheme, _)| scheme)
    }

    /// Return the target portion after `scheme://`, or the full raw string for bare legacy paths.
    pub fn target(&self) -> &str {
        self.0
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&self.0)
    }
}

impl From<&str> for Endpoint {
    fn from(value: &str) -> Self {
        Self(value.into())
    }
}

impl From<String> for Endpoint {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

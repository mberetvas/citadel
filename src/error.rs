use thiserror::Error;

/// Shared library error type for `citadel`.
#[derive(Debug, Error)]
pub enum VaultError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("invalid query: {0}")]
    InvalidQuery(String),

    #[error("query timed out: {0}")]
    QueryTimeout(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("already running: {0}")]
    AlreadyRunning(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("{0}")]
    Other(String),

    /// A Source mutation refused by the safety posture rules; `reason_code` is one of
    /// [`policy_reason`]'s stable codes, which MCP clients and tests may match on.
    #[error("policy rejected ({reason_code}): {message}")]
    PolicyRejected {
        reason_code: &'static str,
        message: String,
    },
}

/// Stable reason codes carried by [`VaultError::PolicyRejected`].
pub mod policy_reason {
    pub const SAFETY_LEVEL_NONE_FORBIDDEN: &str = "safety_level_none_forbidden";
    pub const SAFETY_LEVEL_BELOW_DEFAULT: &str = "safety_level_below_default";
    pub const POSTURE_FLOOR_VIOLATION: &str = "posture_floor_violation";
    pub const LEVEL_DOWNGRADE_FORBIDDEN: &str = "level_downgrade_forbidden";
    pub const RENDER_JS_DOWNGRADE_FORBIDDEN: &str = "render_js_downgrade_forbidden";
    pub const REMOVE_ABOVE_DEFAULT_POSTURE: &str = "remove_above_default_posture";
    pub const MCP_READ_ONLY: &str = "mcp_read_only";

    /// Every reason code, in declaration order.
    pub const ALL: [&str; 7] = [
        SAFETY_LEVEL_NONE_FORBIDDEN,
        SAFETY_LEVEL_BELOW_DEFAULT,
        POSTURE_FLOOR_VIOLATION,
        LEVEL_DOWNGRADE_FORBIDDEN,
        RENDER_JS_DOWNGRADE_FORBIDDEN,
        REMOVE_ABOVE_DEFAULT_POSTURE,
        MCP_READ_ONLY,
    ];
}

impl VaultError {
    /// Build a [`VaultError::PolicyRejected`] for one of [`policy_reason`]'s codes.
    pub fn policy_rejected(reason_code: &'static str, message: impl Into<String>) -> Self {
        Self::PolicyRejected {
            reason_code,
            message: message.into(),
        }
    }
}

/// Convenience result alias using [`VaultError`].
pub type Result<T> = std::result::Result<T, VaultError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_reason_codes_are_stable_and_distinct() {
        assert_eq!(
            policy_reason::ALL,
            [
                "safety_level_none_forbidden",
                "safety_level_below_default",
                "posture_floor_violation",
                "level_downgrade_forbidden",
                "render_js_downgrade_forbidden",
                "remove_above_default_posture",
                "mcp_read_only",
            ]
        );
        let unique: std::collections::BTreeSet<_> = policy_reason::ALL.iter().collect();
        assert_eq!(unique.len(), policy_reason::ALL.len());
    }

    #[test]
    fn policy_rejected_carries_code_and_message() {
        let err = VaultError::policy_rejected(policy_reason::MCP_READ_ONLY, "manage is disabled");
        match &err {
            VaultError::PolicyRejected {
                reason_code,
                message,
            } => {
                assert_eq!(*reason_code, "mcp_read_only");
                assert_eq!(message, "manage is disabled");
            }
            other => panic!("unexpected error {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "policy rejected (mcp_read_only): manage is disabled"
        );
    }
}

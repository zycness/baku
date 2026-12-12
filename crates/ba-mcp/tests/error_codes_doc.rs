//! `ba describe --errors` / `ba_describe {"errors": true}` is the one list of error codes:
//! it must list every `ErrorCode` and every code the MCP client raises itself, once each,
//! with a meaning, a fix and the retryability scripts branch on.

use ba_mcp::client::{CODE_CONNECTION_ERROR, CODE_DAEMON_ERROR, CODE_PROTOCOL_ERROR, CODE_TIMEOUT};
use ba_protocol::ErrorCode;
use std::collections::BTreeSet;

/// Fails to compile when a variant is added, so [`ErrorCode::ALL`] stays complete.
fn listed_in_all(code: ErrorCode) -> bool {
    match code {
        ErrorCode::AuthError
        | ErrorCode::ParseError
        | ErrorCode::UnknownCommand
        | ErrorCode::ValidationError
        | ErrorCode::NotFound
        | ErrorCode::InvalidState
        | ErrorCode::DriverUnsafe
        | ErrorCode::BlenderError
        | ErrorCode::JobCancelled
        | ErrorCode::SessionStopping
        | ErrorCode::Timeout
        | ErrorCode::ScriptError
        | ErrorCode::InternalError => ErrorCode::ALL.contains(&code),
    }
}

#[test]
fn error_catalog_lists_every_error_code() {
    let catalog = ba_mcp::result::error_catalog();
    let entries = catalog["errors"].as_array().unwrap();
    let listed: Vec<&str> = entries
        .iter()
        .map(|entry| entry["code"].as_str().unwrap())
        .collect();
    let unique: BTreeSet<&str> = listed.iter().copied().collect();
    assert_eq!(unique.len(), listed.len(), "each code once: {listed:?}");

    let mut expected: BTreeSet<&str> = ErrorCode::ALL
        .iter()
        .inspect(|code| assert!(listed_in_all(**code)))
        .map(|code| code.as_str())
        .collect();
    expected.extend([
        CODE_CONNECTION_ERROR,
        CODE_TIMEOUT,
        CODE_DAEMON_ERROR,
        CODE_PROTOCOL_ERROR,
        "SERVER_BUSY",
        "SESSION_CAPACITY",
        "SESSION_RESTORE_FAILED",
        "OUTCOME_UNKNOWN",
    ]);
    assert_eq!(unique, expected);
    for entry in entries {
        let code = entry["code"].as_str().unwrap();
        for key in ["meaning", "fix"] {
            assert!(
                entry[key]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty()),
                "{code}: {key}"
            );
        }
        assert_eq!(
            entry["retryable"],
            ba_mcp::result::retryable(code),
            "{code}: retryable"
        );
    }
}

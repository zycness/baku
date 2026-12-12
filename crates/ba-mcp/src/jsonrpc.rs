//! Minimal JSON-RPC 2.0 message builders shared by the MCP server.

use serde_json::{Value, json};

pub const JSONRPC_VERSION: &str = "2.0";

// JSON-RPC 2.0 reserved error codes.
pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

/// A protocol-level JSON-RPC error (as opposed to a tool execution error).
#[derive(Debug, Clone)]
pub struct ProtocolError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl ProtocolError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }
}

/// Build a successful JSON-RPC response.
pub fn result_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    })
}

/// Build a JSON-RPC error response. The id is null when the request id could
/// not be determined (parse errors / invalid requests).
pub fn error_response(id: Value, error: &ProtocolError) -> Value {
    let mut err = json!({
        "code": error.code,
        "message": error.message,
    });
    if let Some(data) = &error.data {
        err["data"] = data.clone();
    }
    json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": err,
    })
}

/// Extract a response id from a request object, falling back to null.
/// MCP forbids null request ids, so callers reject those explicitly.
pub fn response_id(object: &serde_json::Map<String, Value>) -> Value {
    match object.get("id") {
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Number(n)) => Value::Number(n.clone()),
        _ => Value::Null,
    }
}

/// Validate an MCP request id: strings and integers are accepted, null and
/// composite values are not.
pub fn valid_request_id(value: &Value) -> bool {
    value.is_string() || value.is_i64() || value.is_u64()
}

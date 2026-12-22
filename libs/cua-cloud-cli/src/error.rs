// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Error types, API error envelopes, and process exit codes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable process exit codes defined by the Cua Cloud CLI contract.
pub mod exit_code {
    pub const OK: i32 = 0;
    pub const FAILURE: i32 = 1;
    pub const INVALID_ARG: i32 = 2;
    pub const NOT_FOUND: i32 = 3;
    pub const PRECONDITION: i32 = 4;
    pub const TRANSPORT: i32 = 5;
    pub const AUTH: i32 = 6;
    pub const CAPACITY: i32 = 8;
    pub const SIGINT: i32 = 130;
}

/// Wire error envelope returned by `/v1` and `/mcp` HTTP errors.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiErrorEnvelope {
    pub error: ApiErrorBody,
}

/// Body inside [`ApiErrorEnvelope`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Structured details for a `/v1` or `/mcp` HTTP error response.
#[derive(Debug, Clone)]
pub struct ApiErrorDetail {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub request_id: Option<String>,
    pub details: Option<Value>,
    pub retry_after: Option<String>,
}

/// Unified CLI error mapping cleanly to stderr output and an exit code.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error("{}", .0.message)]
    Api(Box<ApiErrorDetail>),
    #[error("{0}")]
    InvalidArg(String),
    #[error("{0}")]
    Auth(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Precondition(String),
    #[error("{0}")]
    MissingPlugin(String),
    #[error("{0}")]
    Transport(String),
    #[error("{0}")]
    General(String),
    #[error("interrupted")]
    Interrupted,
}

impl CliError {
    /// Parse an HTTP error response body into a [`CliError`].
    pub fn from_http_response(
        status: u16,
        body: &str,
        header_request_id: Option<String>,
        retry_after: Option<String>,
    ) -> Self {
        if let Ok(env) = serde_json::from_str::<ApiErrorEnvelope>(body) {
            return Self::Api(Box::new(ApiErrorDetail {
                status,
                code: env.error.code,
                message: env.error.message,
                request_id: env.error.request_id.or(header_request_id),
                details: env.error.details,
                retry_after,
            }));
        }
        let trimmed = body.trim();
        let message = if trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {trimmed}")
        };
        Self::Api(Box::new(ApiErrorDetail {
            status,
            code: default_code_for_status(status).to_string(),
            message,
            request_id: header_request_id,
            details: None,
            retry_after,
        }))
    }

    /// Return the CLI exit code for this error.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::InvalidArg(_) => exit_code::INVALID_ARG,
            Self::Auth(_) => exit_code::AUTH,
            Self::NotFound(_) => exit_code::NOT_FOUND,
            Self::Precondition(_) | Self::MissingPlugin(_) => exit_code::PRECONDITION,
            Self::Transport(_) => exit_code::TRANSPORT,
            Self::General(_) => exit_code::FAILURE,
            Self::Interrupted => exit_code::SIGINT,
            Self::Api(detail) => {
                if detail.code == "capacity_limit" {
                    return exit_code::CAPACITY;
                }
                match detail.status {
                    400 | 413 | 421 | 426 => exit_code::INVALID_ARG,
                    401 | 403 => exit_code::AUTH,
                    404 => exit_code::NOT_FOUND,
                    402 | 409 | 412 => exit_code::PRECONDITION,
                    429 | 502 | 503 | 504 => exit_code::TRANSPORT,
                    _ => exit_code::FAILURE,
                }
            }
        }
    }

    /// Render the error for stderr, either as JSON (`--json`) or human-readable text.
    pub fn render(&self, json: bool) -> String {
        if json {
            let envelope = match self {
                Self::Api(detail) => ApiErrorEnvelope {
                    error: ApiErrorBody {
                        code: detail.code.clone(),
                        message: detail.message.clone(),
                        request_id: detail.request_id.clone(),
                        details: detail.details.clone(),
                    },
                },
                other => ApiErrorEnvelope {
                    error: ApiErrorBody {
                        code: other.machine_code().to_string(),
                        message: other.to_string(),
                        request_id: None,
                        details: None,
                    },
                },
            };
            serde_json::to_string(&envelope).unwrap_or_else(|_| {
                r#"{"error":{"code":"internal","message":"failed to encode error"}}"#.to_string()
            })
        } else {
            match self {
                Self::Api(detail) => {
                    let mut out = format!("error ({}): {}", detail.code, detail.message);
                    if let Some(url) = detail
                        .details
                        .as_ref()
                        .and_then(|d| d.get("upgrade_url"))
                        .and_then(Value::as_str)
                    {
                        out.push_str(&format!("\n  upgrade: {url}"));
                    }
                    if let Some(ra) = &detail.retry_after {
                        out.push_str(&format!("\n  retry-after: {ra}s"));
                    }
                    if let Some(rid) = &detail.request_id {
                        out.push_str(&format!("\n  request-id: {rid}"));
                    }
                    out
                }
                Self::Interrupted => "interrupted".to_string(),
                other => format!("error: {other}"),
            }
        }
    }

    fn machine_code(&self) -> &'static str {
        match self {
            Self::InvalidArg(_) => "invalid_argument",
            Self::Auth(_) => "unauthenticated",
            Self::NotFound(_) => "not_found",
            Self::Precondition(_) => "failed_precondition",
            Self::MissingPlugin(_) => "missing_plugin",
            Self::Transport(_) => "unavailable",
            Self::General(_) => "error",
            Self::Interrupted => "interrupted",
            Self::Api(_) => "api_error",
        }
    }
}

fn default_code_for_status(status: u16) -> &'static str {
    match status {
        400 => "invalid_argument",
        401 => "unauthenticated",
        402 => "plan_limit_reached",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        412 => "failed_precondition",
        413 => "body_too_large",
        421 => "misdirected",
        426 => "upgrade_required",
        429 => "rate_limited",
        503 => "unavailable",
        504 => "deadline_exceeded",
        _ => "internal",
    }
}

pub type Result<T> = std::result::Result<T, CliError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_api_error_and_exit_codes() {
        let body = r#"{"error":{"code":"plan_limit_reached","message":"Desktop limit reached","request_id":"req-123","details":{"upgrade_url":"https://cua.ai/billing"}}}"#;
        let err = CliError::from_http_response(402, body, None, None);
        assert_eq!(err.exit_code(), exit_code::PRECONDITION);
        let text = err.render(false);
        assert!(text.contains("plan_limit_reached"));
        assert!(text.contains("Desktop limit reached"));
        assert!(text.contains("req-123"));
        assert!(text.contains("https://cua.ai/billing"));

        let rendered_json: Value = serde_json::from_str(&err.render(true)).unwrap();
        assert_eq!(rendered_json["error"]["code"], "plan_limit_reached");
        assert_eq!(rendered_json["error"]["request_id"], "req-123");
    }

    #[test]
    fn capacity_limit_maps_to_exit_code_8() {
        let body = r#"{"error":{"code":"capacity_limit","message":"Temporarily out of capacity"}}"#;
        let err = CliError::from_http_response(503, body, Some("hdr-1".into()), None);
        assert_eq!(err.exit_code(), exit_code::CAPACITY);
        assert!(err.render(false).contains("hdr-1"));
    }

    #[test]
    fn status_codes_map_to_contract_exit_codes() {
        let cases = [
            (400, "invalid_argument", exit_code::INVALID_ARG),
            (401, "unauthenticated", exit_code::AUTH),
            (403, "forbidden", exit_code::AUTH),
            (404, "not_found", exit_code::NOT_FOUND),
            (409, "idempotency_conflict", exit_code::PRECONDITION),
            (412, "failed_precondition", exit_code::PRECONDITION),
            (413, "body_too_large", exit_code::INVALID_ARG),
            (421, "misdirected", exit_code::INVALID_ARG),
            (426, "upgrade_required", exit_code::INVALID_ARG),
            (429, "rate_limited", exit_code::TRANSPORT),
            (500, "internal", exit_code::FAILURE),
            (503, "unavailable", exit_code::TRANSPORT),
            (504, "deadline_exceeded", exit_code::TRANSPORT),
        ];
        for (status, code, want) in cases {
            let body = format!(r#"{{"error":{{"code":"{code}","message":"msg"}}}}"#);
            let err = CliError::from_http_response(status, &body, None, None);
            assert_eq!(err.exit_code(), want, "status={status} code={code}");
        }
    }

    #[test]
    fn plain_text_http_error_falls_back_cleanly() {
        let err =
            CliError::from_http_response(429, "slow down", Some("r1".into()), Some("5".into()));
        assert_eq!(err.exit_code(), exit_code::TRANSPORT);
        let rendered = err.render(false);
        assert!(rendered.contains("rate_limited"));
        assert!(rendered.contains("slow down"));
        assert!(rendered.contains("retry-after: 5s"));
    }
}

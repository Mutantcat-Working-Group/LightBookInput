//! 记住接口明确拒绝的可选参数；每次降级都改变请求，后续请求直接使用兼容写法。

use std::sync::atomic::{AtomicU8, Ordering};

use async_openai::error::OpenAIError;
use reqwest::StatusCode;
use serde_json::Value;

const COMPLETION_TOKENS: u8 = 1;
const TEMPERATURE: u8 = 2;
const REASONING_EFFORT: u8 = 4;
const THINKING: u8 = 8;

/// 新 token 字段把推理也算在上限内；保留调用方额度，并预留有限的推理空间。
const REASONING_TOKENS: u64 = 4096;

const PARAMETERS: [(&str, u8); 4] = [
    ("max_tokens", COMPLETION_TOKENS),
    ("temperature", TEMPERATURE),
    ("reasoning_effort", REASONING_EFFORT),
    ("thinking", THINKING),
];

#[derive(Default)]
pub(super) struct RequestParameters {
    rejected: AtomicU8,
}

impl RequestParameters {
    pub fn apply(&self, body: &mut Value) {
        let Some(fields) = body.as_object_mut() else {
            return;
        };
        let rejected = self.rejected.load(Ordering::Relaxed);
        if rejected & COMPLETION_TOKENS != 0
            && let Some(tokens) = fields.get("max_tokens").and_then(Value::as_u64)
        {
            fields.remove("max_tokens");
            fields.insert(
                "max_completion_tokens".to_owned(),
                tokens.saturating_add(REASONING_TOKENS).into(),
            );
        }
        for (field, flag) in &PARAMETERS[1..] {
            if rejected & flag != 0 {
                fields.remove(*field);
            }
        }
    }

    pub fn reject(&self, error: &OpenAIError, body: &mut Value) -> bool {
        let OpenAIError::ApiError(response) = error else {
            return false;
        };
        if !matches!(
            response.status_code,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            return false;
        }
        let error = &response.api_error;
        let message = error.message.to_lowercase();
        let unsupported = matches!(
            error.code.as_deref(),
            Some("unsupported_parameter" | "unknown_parameter" | "unsupported_value")
        ) || [
            "unsupported",
            "not supported",
            "does not support",
            "unknown parameter",
            "unrecognized parameter",
            "not allowed",
            "not permitted",
            "invalid option",
            "不支持",
            "未知参数",
        ]
        .iter()
        .any(|phrase| message.contains(phrase));
        if !unsupported {
            return false;
        }
        let parameter = if let Some(parameter) = error.param.as_deref() {
            // thinking.type 这类子字段被拒时，去掉整个可选对象。
            PARAMETERS
                .iter()
                .find(|(field, _)| parameter.split('.').next() == Some(*field))
        } else {
            let mut mentioned = PARAMETERS.iter().filter(|(field, _)| {
                body.get(*field).is_some()
                    && message
                        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                        .any(|word| word == *field)
            });
            let first = mentioned.next();
            // 没有结构化字段时，只在指向唯一可选参数的情况下重试。
            if mentioned.next().is_some() {
                return false;
            }
            first
        };
        let Some((parameter, flag)) = parameter else {
            return false;
        };
        if *parameter == "max_tokens" {
            let plain = message.replace(['\'', '"', '`'], "");
            let field_rejected = matches!(
                error.code.as_deref(),
                Some("unsupported_parameter" | "unknown_parameter")
            ) || [
                "unsupported parameter",
                "unknown parameter",
                "unrecognized parameter",
                "max_tokens is not supported",
                "max_tokens is unsupported",
                "max_completion_tokens",
            ]
            .iter()
            .any(|phrase| plain.contains(phrase));
            if !field_rejected {
                return false;
            }
        }
        if body.get(*parameter).is_none() {
            return false;
        }
        let previous = self.rejected.fetch_or(*flag, Ordering::Relaxed);
        if previous & *flag != 0 {
            return false;
        }
        self.apply(body);
        true
    }

    pub fn disable_thinking(&self) {
        self.rejected
            .fetch_or(REASONING_EFFORT | THINKING, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_openai::error::{ApiError, ApiErrorResponse};

    fn api_error(status: u16, message: &str, param: Option<&str>) -> OpenAIError {
        OpenAIError::ApiError(ApiErrorResponse {
            status_code: StatusCode::from_u16(status).unwrap(),
            api_error: ApiError {
                message: message.to_owned(),
                r#type: None,
                param: param.map(str::to_owned),
                code: None,
                misalignment: None,
            },
        })
    }

    #[test]
    fn unsupported_temperature_is_removed_and_remembered() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({
            "model": "m", "temperature": 0.3, "max_tokens": 200,
        });
        assert!(parameters.reject(
            &api_error(
                400,
                "Unsupported parameter: temperature",
                Some("temperature")
            ),
            &mut body
        ));
        assert!(body.get("temperature").is_none());
        assert_eq!(body["max_tokens"], 200);
        // 记住后下一次请求直接不带它，不必再挨一次拒。
        let mut next = serde_json::json!({"temperature": 0.3, "max_tokens": 200});
        parameters.apply(&mut next);
        assert!(next.get("temperature").is_none());
        assert_eq!(next["max_tokens"], 200);
    }

    #[test]
    fn unsupported_max_tokens_switches_to_completion_tokens() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({"max_tokens": 200, "temperature": 0.3});
        assert!(parameters.reject(
            &api_error(
                400,
                "Unsupported parameter: 'max_tokens' is not supported with this model.",
                Some("max_tokens")
            ),
            &mut body
        ));
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["max_completion_tokens"], 200 + REASONING_TOKENS);
        assert_eq!(body["temperature"], 0.3);
    }

    #[test]
    fn unrelated_errors_are_not_retried() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({"max_tokens": 200});
        assert!(!parameters.reject(
            &api_error(400, "Invalid model name", Some("model")),
            &mut body
        ));
        assert!(!parameters.reject(
            &api_error(500, "unsupported", Some("max_tokens")),
            &mut body
        ));
        assert_eq!(body["max_tokens"], 200);
    }

    #[test]
    fn ambiguous_messages_without_a_param_are_not_retried() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({"max_tokens": 200, "temperature": 0.3});
        assert!(!parameters.reject(
            &api_error(400, "unsupported request shape", None),
            &mut body
        ));
        assert_eq!(body["max_tokens"], 200);
        assert_eq!(body["temperature"], 0.3);
    }

    #[test]
    fn removed_parameters_are_not_retried_again() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({"max_tokens": 200, "temperature": 0.3});
        let error = api_error(
            400,
            "Unsupported parameter: temperature",
            Some("temperature"),
        );
        assert!(parameters.reject(&error, &mut body));
        assert!(!parameters.reject(&error, &mut body));
    }

    #[test]
    fn absent_parameters_are_not_retried() {
        let parameters = RequestParameters::default();
        let mut body = serde_json::json!({"max_tokens": 200});
        assert!(!parameters.reject(
            &api_error(
                400,
                "Unsupported parameter: temperature",
                Some("temperature")
            ),
            &mut body
        ));
        assert_eq!(body["max_tokens"], 200);
    }

    #[test]
    fn invalid_max_tokens_value_is_not_rewritten() {
        let parameters = RequestParameters::default();
        for message in [
            "max_tokens must be less than remaining context",
            "Unsupported value for max_tokens",
        ] {
            let mut body = serde_json::json!({"max_tokens": 200});
            assert!(!parameters.reject(&api_error(400, message, Some("max_tokens")), &mut body));
            assert_eq!(body["max_tokens"], 200);
        }
    }

    #[test]
    fn disabling_thinking_removes_both_switches() {
        let parameters = RequestParameters::default();
        parameters.disable_thinking();
        let mut body = serde_json::json!({
            "reasoning_effort": "none",
            "thinking": {"type": "disabled"},
            "temperature": 0.3,
        });
        parameters.apply(&mut body);
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
        assert_eq!(body["temperature"], 0.3);
    }
}

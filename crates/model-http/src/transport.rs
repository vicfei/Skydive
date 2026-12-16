//! Talking to an OpenAI-compatible chat API.

use crate::wire::ChatRequest;
use async_trait::async_trait;
use std::time::Duration;

/// How much of an endpoint's refusal is kept, for the record.
const BODY_KEPT: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("the model endpoint answered {status}: {body}")]
    Status { status: u16, body: String },
    #[error("the model endpoint did not answer in time")]
    Timeout,
    #[error("the model endpoint could not be reached: {detail}")]
    Unreachable { detail: String },
    #[error("the model endpoint's answer could not be read: {detail}")]
    Malformed { detail: String },
}

/// Carries one request to a model and its answer back.
#[async_trait]
pub trait ChatTransport: Send + Sync {
    /// Sends one chat-completion request and returns what the assistant said.
    async fn complete(&self, request: &ChatRequest) -> Result<String, TransportError>;
}

/// The chat-completion endpoint of any OpenAI-compatible API.
pub struct HttpTransport {
    client: reqwest::Client,
    url: String,
    api_key: String,
}

impl HttpTransport {
    /// `base_url` is everything before `/chat/completions`, for example
    /// `https://api.openai.com/v1`.
    pub fn new(
        base_url: &str,
        api_key: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| TransportError::Unreachable {
                detail: error.to_string(),
            })?;
        Ok(Self {
            client,
            url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            api_key: api_key.into(),
        })
    }

    /// Where requests go.
    pub fn url(&self) -> &str {
        &self.url
    }
}

#[async_trait]
impl ChatTransport for HttpTransport {
    async fn complete(&self, request: &ChatRequest) -> Result<String, TransportError> {
        let response = self
            .client
            .post(&self.url)
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    TransportError::Timeout
                } else {
                    // the key travels in a header, so what the error says of the URL says nothing of it
                    TransportError::Unreachable {
                        detail: error.to_string(),
                    }
                }
            })?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|error| TransportError::Unreachable {
                detail: error.to_string(),
            })?;
        if !(200..300).contains(&status) {
            let kept: String = body.chars().take(BODY_KEPT).collect();
            return Err(TransportError::Status { status, body: kept });
        }
        let answer: crate::wire::ChatResponse =
            serde_json::from_str(&body).map_err(|error| TransportError::Malformed {
                detail: error.to_string(),
            })?;
        answer.text().ok_or_else(|| TransportError::Malformed {
            detail: "the answer holds no message".to_owned(),
        })
    }
}

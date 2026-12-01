use std::io;
use std::time::Duration;

use reqwest::header::{ACCEPT, HeaderValue, USER_AGENT};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::Value;

use crate::core::{ProviderId, RateLimitInfo, UsageSnapshot, UsageStatus};

use super::headers::{json_timestamp, parse_duration, rate_limits, retry_after};
use super::{UsageFuture, UsageProvider};

/// The selected provider determines the endpoint, authentication and response shape.
pub struct CloudProvider {
    id: ProviderId,
    endpoint: String,
    api_key: Option<String>,
    client: Client,
}

impl CloudProvider {
    pub fn new(id: ProviderId, api_key: Option<String>) -> io::Result<Self> {
        let endpoint = match id {
            ProviderId::OpenAI => "https://api.openai.com/v1/models",
            ProviderId::Anthropic => "https://api.anthropic.com/v1/models",
            ProviderId::Gemini => "https://generativelanguage.googleapis.com/v1beta/models",
            ProviderId::OpenRouter => "https://openrouter.ai/api/v1/credits",
            ProviderId::XAI => "https://api.x.ai/v1/models",
            ProviderId::DeepSeek => "https://api.deepseek.com/user/balance",
            ProviderId::Mistral => "https://api.mistral.ai/v1/models",
            ProviderId::Groq => "https://api.groq.com/openai/v1/models",
            ProviderId::GitHubModels => "https://api.github.com/rate_limit",
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a cloud provider ID is required",
                ));
            }
        };
        let client = Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(io::Error::other)?;
        let api_key = api_key.map(|key| key.trim().to_owned()).filter(|key| !key.is_empty());
        Ok(Self { id, endpoint: endpoint.to_owned(), api_key, client })
    }

    fn request(&self, key: &str) -> Result<RequestBuilder, reqwest::header::InvalidHeaderValue> {
        let request = self.client.get(&self.endpoint).header(USER_AGENT, "llm-usage-board");
        let secret_header = match self.id {
            ProviderId::Anthropic => "x-api-key",
            ProviderId::Gemini => "x-goog-api-key",
            _ => return Ok(request.bearer_auth(key)),
        };
        let mut secret = HeaderValue::from_str(key)?;
        secret.set_sensitive(true);
        let request = request.header(secret_header, secret);
        if self.id == ProviderId::Anthropic {
            return Ok(request.header("anthropic-version", "2023-06-01"));
        }
        Ok(request)
    }

    fn message(&self, status: UsageStatus, message: impl Into<String>) -> UsageSnapshot {
        let mut snapshot = UsageSnapshot::new(self.id, status);
        snapshot.message = Some(message.into());
        snapshot
    }

    async fn probe(&self) -> UsageSnapshot {
        let Some(key) = &self.api_key else {
            return self.message(UsageStatus::Unconfigured, "An API key is required");
        };
        let Ok(mut request) = self.request(key) else {
            return self.message(UsageStatus::Error, "The API key is not a valid header value");
        };
        request = request.header(
            ACCEPT,
            if self.id == ProviderId::GitHubModels {
                "application/vnd.github+json"
            } else {
                "application/json"
            },
        );
        match request.send().await {
            Ok(response) => self.parse_response(response).await,
            Err(error) if error.is_timeout() => {
                self.message(UsageStatus::Error, "Usage request timed out")
            }
            Err(_) => self.message(UsageStatus::Error, "Usage request failed"),
        }
    }

    async fn parse_response(&self, response: Response) -> UsageSnapshot {
        let status = response.status();
        let headers = response.headers();
        let mut snapshot = UsageSnapshot::new(self.id, UsageStatus::Online);
        snapshot.retry_after = retry_after(headers, snapshot.observed_at);
        let resource = headers.get("x-ratelimit-resource").and_then(|value| value.to_str().ok());
        let limits = rate_limits(headers, snapshot.observed_at);
        snapshot.limits = if self.id == ProviderId::GitHubModels {
            // These counters describe the GitHub REST API's core resource.
            limits
                .into_iter()
                .filter(|limit| limit.name == "requests" && resource.is_none_or(|name| name == "core"))
                .map(|mut limit| {
                    limit.name = "rest-core".to_owned();
                    limit
                })
                .collect()
        } else {
            limits
        };

        if !status.is_success() {
            let github_throttle = self.id == ProviderId::GitHubModels
                && status == StatusCode::FORBIDDEN
                && (snapshot.retry_after.is_some()
                    || snapshot.limits.iter().any(|limit| limit.remaining == Some(0.0)));
            snapshot.status = if github_throttle
                || matches!(status, StatusCode::TOO_MANY_REQUESTS | StatusCode::PAYMENT_REQUIRED)
            {
                UsageStatus::RateLimited
            } else {
                UsageStatus::Error
            };
            snapshot.message = Some(format!("Usage endpoint returned HTTP {}", status.as_u16()));
            if self.id == ProviderId::Gemini
                && snapshot.retry_after.is_none()
                && let Ok(body) = response.json::<Value>().await
            {
                snapshot.retry_after = gemini_retry_after(&body);
            }
            return snapshot;
        }

        let parsed = response
            .json::<Value>()
            .await
            .ok()
            .filter(|body| body.get("error").is_none_or(Value::is_null))
            .is_some_and(|body| apply_body(self.id, &body, &mut snapshot));
        if parsed {
            snapshot.apply_limits();
        } else {
            snapshot.status = UsageStatus::Error;
            snapshot.message = Some("Usage endpoint returned an unexpected response".to_owned());
        }
        snapshot
    }
}

impl UsageProvider for CloudProvider {
    fn id(&self) -> ProviderId {
        self.id
    }

    fn fetch_usage(&self) -> UsageFuture<'_> {
        Box::pin(self.probe())
    }
}

fn apply_body(id: ProviderId, body: &Value, snapshot: &mut UsageSnapshot) -> bool {
    match id {
        ProviderId::OpenRouter => openrouter_credits(body, snapshot),
        ProviderId::DeepSeek => deepseek_balance(body, snapshot),
        ProviderId::GitHubModels => github_quota(body, snapshot),
        _ => {
            let field = if id == ProviderId::Gemini { "models" } else { "data" };
            snapshot.models_returned = body[field].as_array().map(Vec::len);
            snapshot.models_returned.is_some()
        }
    }
}

fn openrouter_credits(body: &Value, snapshot: &mut UsageSnapshot) -> bool {
    let data = &body["data"];
    let Some((total, used)) = money(&data["total_credits"]).zip(money(&data["total_usage"])) else {
        return false;
    };
    let mut limit = RateLimitInfo::new("credits", "USD");
    limit.limit = Some(total);
    limit.remaining = Some((total - used).max(0.0));
    snapshot.limits.push(limit);
    true
}

fn deepseek_balance(body: &Value, snapshot: &mut UsageSnapshot) -> bool {
    let Some(available) = body["is_available"].as_bool() else {
        return false;
    };
    let Some(entries) = body["balance_infos"].as_array() else {
        return false;
    };
    let balances: Option<Vec<_>> = entries
        .iter()
        .map(|entry| {
            let currency = entry["currency"].as_str().filter(|currency| !currency.is_empty())?;
            let mut limit = RateLimitInfo::new(format!("balance-{currency}"), currency);
            limit.remaining = Some(money(&entry["total_balance"])?);
            Some(limit)
        })
        .collect();
    let Some(balances) = balances else { return false };
    snapshot.limits.extend(balances);
    if !available {
        snapshot.status = UsageStatus::RateLimited;
        snapshot.message = Some("Account balance is insufficient".to_owned());
    }
    true
}

fn github_quota(body: &Value, snapshot: &mut UsageSnapshot) -> bool {
    let core = body.pointer("/resources/core").or_else(|| body.get("rate"));
    let Some(core) = core else { return false };
    let Some((limit, remaining)) = core["limit"].as_u64().zip(core["remaining"].as_u64()) else {
        return false;
    };
    if snapshot.limits.is_empty() {
        snapshot.limits.push(RateLimitInfo::new("rest-core", "requests"));
    }
    let metric = &mut snapshot.limits[0];
    metric.limit.get_or_insert(limit as f64);
    metric.remaining.get_or_insert(remaining as f64);
    if metric.reset_at.is_none() {
        metric.reset_at = json_timestamp(&core["reset"]);
    }
    true
}

fn money(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|amount| amount.is_finite())
}

fn gemini_retry_after(body: &Value) -> Option<Duration> {
    body.pointer("/error/details")?.as_array()?.iter().find_map(|detail| {
        if detail["@type"].as_str()? != "type.googleapis.com/google.rpc.RetryInfo" {
            return None;
        }
        parse_duration(detail["retryDelay"].as_str()?)
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::core::ProviderOrigin;

    use super::*;

    #[tokio::test]
    async fn each_adapter_uses_its_endpoint_and_authentication() {
        let server = MockServer::start().await;
        let cases = [
            (ProviderId::OpenAI, "api.openai.com", "/v1/models"),
            (ProviderId::Anthropic, "api.anthropic.com", "/v1/models"),
            (ProviderId::Gemini, "generativelanguage.googleapis.com", "/v1beta/models"),
            (ProviderId::OpenRouter, "openrouter.ai", "/api/v1/credits"),
            (ProviderId::XAI, "api.x.ai", "/v1/models"),
            (ProviderId::DeepSeek, "api.deepseek.com", "/user/balance"),
            (ProviderId::Mistral, "api.mistral.ai", "/v1/models"),
            (ProviderId::Groq, "api.groq.com", "/openai/v1/models"),
            (ProviderId::GitHubModels, "api.github.com", "/rate_limit"),
        ];
        for (id, host, endpoint) in cases {
            let mut provider = CloudProvider::new(id, Some("test-key".to_owned())).unwrap();
            let production_url = reqwest::Url::parse(&provider.endpoint).unwrap();
            assert_eq!(production_url.scheme(), "https");
            assert_eq!(production_url.host_str(), Some(host));
            assert_eq!(production_url.path(), endpoint);

            let mut mock = Mock::given(method("GET")).and(path(endpoint));
            mock = match id {
                ProviderId::Anthropic => mock
                    .and(header("x-api-key", "test-key"))
                    .and(header("anthropic-version", "2023-06-01")),
                ProviderId::Gemini => mock.and(header("x-goog-api-key", "test-key")),
                _ => mock.and(header("authorization", "Bearer test-key")),
            };
            let body = match id {
                ProviderId::OpenRouter => json!({"data": {"total_credits": 12.5, "total_usage": 4.25}}),
                ProviderId::DeepSeek => json!({
                    "is_available": true,
                    "balance_infos": [{"currency": "CNY", "total_balance": "1.25"}]
                }),
                ProviderId::GitHubModels => json!({"resources": {"core": {"limit": 5000, "remaining": 3000}}}),
                ProviderId::Gemini => json!({"models": [{"name": "models/test"}]}),
                _ => json!({"data": [{"id": "test"}]}),
            };
            let _mock = mock
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            provider.endpoint = format!("{}{endpoint}", server.uri());
            let snapshot = provider.fetch_usage().await;
            assert_eq!(snapshot.provider_id, id);
            assert_eq!(snapshot.origin, ProviderOrigin::CloudApi);
            assert_eq!(snapshot.status, UsageStatus::Online);
            match id {
                ProviderId::OpenRouter => {
                    assert_eq!(snapshot.limits[0].remaining, Some(8.25));
                }
                ProviderId::DeepSeek => {
                    assert_eq!(snapshot.limits[0].unit, "CNY");
                    assert_eq!(snapshot.limits[0].remaining, Some(1.25));
                }
                ProviderId::GitHubModels => {
                    assert_eq!(snapshot.limits[0].name, "rest-core");
                    assert_eq!(snapshot.limits[0].remaining, Some(3000.0));
                }
                _ => assert_eq!(snapshot.models_returned, Some(1)),
            }
        }
    }

    #[tokio::test]
    async fn throttle_response_preserves_headers() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429)
                .insert_header("retry-after", "42")
                .insert_header("anthropic-ratelimit-requests-limit", "50")
                .insert_header("anthropic-ratelimit-requests-remaining", "0"))
            .mount(&server)
            .await;
        let mut provider = CloudProvider::new(ProviderId::Anthropic, Some("test-key".into())).unwrap();
        provider.endpoint = server.uri();

        let snapshot = provider.fetch_usage().await;
        assert_eq!(snapshot.status, UsageStatus::RateLimited);
        assert_eq!(snapshot.retry_after, Some(Duration::from_secs(42)));
        assert_eq!(snapshot.limits[0].limit, Some(50.0));
        assert_eq!(snapshot.limits[0].remaining, Some(0.0));
    }

    #[tokio::test]
    async fn github_rest_headers_override_json_core_values() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200)
                .insert_header("x-ratelimit-resource", "core")
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(json!({"resources": {"core": {"limit": 5000, "remaining": 1000}}})))
            .mount(&server)
            .await;
        let mut provider = CloudProvider::new(ProviderId::GitHubModels, Some("test-key".into())).unwrap();
        provider.endpoint = server.uri();

        let snapshot = provider.fetch_usage().await;
        assert_eq!(snapshot.status, UsageStatus::RateLimited);
        assert_eq!(snapshot.limits[0].limit, Some(5000.0));
        assert_eq!(snapshot.limits[0].remaining, Some(0.0));
    }

    #[tokio::test]
    async fn missing_credentials_return_unconfigured_and_invalid_json_returns_error() {
        let no_key = CloudProvider::new(ProviderId::OpenAI, Some("  ".into())).unwrap();
        assert_eq!(no_key.fetch_usage().await.status, UsageStatus::Unconfigured);
        assert!(CloudProvider::new(ProviderId::CodexLocal, None).is_err());

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>bad response</html>"))
            .mount(&server)
            .await;
        let mut provider = CloudProvider::new(ProviderId::OpenAI, Some("test-key".into())).unwrap();
        provider.endpoint = server.uri();
        assert_eq!(provider.fetch_usage().await.status, UsageStatus::Error);
    }

    #[test]
    fn gemini_protobuf_retry_info_parses_fractional_seconds() {
        let body = json!({"error": {"details": [
            {"@type": "type.googleapis.com/google.rpc.QuotaFailure"},
            {"@type": "type.googleapis.com/google.rpc.RetryInfo", "retryDelay": "2.5s"}
        ]}});
        assert_eq!(gemini_retry_after(&body), Some(Duration::from_millis(2500)));
    }
}

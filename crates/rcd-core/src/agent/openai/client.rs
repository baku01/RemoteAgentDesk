//! Requests to the API: the key, which refusals are worth repeating, and what the user is told
//! of the others.

use std::fmt;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use reqwest::header::HeaderMap;
use reqwest::{Response, Url};
use serde::Serialize;
use serde_json::Value;

pub const API_URL: &str = "https://api.openai.com";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Between two reads: a model may think for minutes without streaming anything.
const READ_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_RETRIES: u32 = 2;
/// Asked to wait longer than this, the user is told instead.
const MAX_WAIT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_CHARS: usize = 500;

/// Codes of a 429 that waiting does not solve.
const OUT_OF_CREDIT: [&str; 6] = [
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

/// The API with one key, which goes nowhere else.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    key: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Client({})", self.base_url)
    }
}

impl Client {
    pub fn new(key: &str) -> Result<Self> {
        Self::at(API_URL, key)
    }

    /// At another address, which gets the key: for a local server in tests.
    pub fn at(base_url: &str, key: &str) -> Result<Self> {
        let key = key.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_graphic()) {
            bail!("a chave da API da OpenAI está vazia ou tem caracteres inválidos");
        }
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("falha ao preparar a conexão com a API da OpenAI")?;
        Ok(Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            key: key.to_string(),
        })
    }

    pub(super) fn url(&self, path: &str) -> Result<Url> {
        Url::parse(&format!("{}{path}", self.base_url)).context("endereço inválido para a API da OpenAI")
    }

    /// Posts `body`, or gets. Only an explicit "not now" is repeated: after a timeout or another
    /// server error the request may have run, and been charged.
    pub(super) async fn send<B: Serialize + Sync>(&self, url: Url, body: Option<&B>) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let request = match body {
                Some(body) => self.http.post(url.clone()).json(body),
                None => self.http.get(url.clone()),
            };
            let sent = request.bearer_auth(&self.key).send().await;
            let sent = sent.map_err(reqwest::Error::without_url);
            let response = sent.context("falha ao chamar a API da OpenAI")?;
            if response.status().is_success() {
                return Ok(response);
            }
            let wait = retry_delay(response.headers(), attempt);
            let refusal = self.refusal(response).await;
            match wait {
                Some(wait) if refusal.is_transient() && attempt < MAX_RETRIES => tokio::time::sleep(wait).await,
                _ => return Err(refusal.into()),
            }
            attempt += 1;
        }
    }

    async fn refusal(&self, response: Response) -> Refusal {
        let status = response.status().as_u16();
        let request_id = response.headers().get("x-request-id").and_then(|v| v.to_str().ok());
        let request_id = request_id.unwrap_or_default().to_string();
        let body: Value = response.json().await.unwrap_or_default();
        let error = &body["error"];
        let code = error["code"].as_str().or(error["type"].as_str());
        // A refused key comes back in the message, partly masked.
        let message = error["message"].as_str().filter(|_| status != 401);
        Refusal {
            status,
            code: code.unwrap_or_default().to_string(),
            param: error["param"].as_str().unwrap_or_default().to_string(),
            message: self.redact(message.unwrap_or_default()),
            request_id,
        }
    }

    /// Text from the API, fit to be shown: short, and without the key or anything like one.
    pub(super) fn redact(&self, text: &str) -> String {
        let text: String = text.replace(&self.key, "…").chars().take(MAX_MESSAGE_CHARS).collect();
        let is_key = |word: &str| word.trim_start_matches(|c: char| !c.is_alphanumeric()).starts_with("sk-");
        text.split_whitespace()
            .map(|word| if is_key(word) { "…" } else { word })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A request the API answered with an error, before generating anything.
#[derive(Debug)]
pub(super) struct Refusal {
    status: u16,
    /// `error.code`, or `error.type` without one.
    code: String,
    param: String,
    message: String,
    request_id: String,
}

impl Refusal {
    fn is_transient(&self) -> bool {
        matches!(
            (self.status, self.code.as_str()),
            (429, "rate_limit_exceeded" | "slow_down") | (503, "server_is_overloaded" | "slow_down")
        )
    }

    /// Whether the request was invalid because of this parameter.
    pub fn is_about(&self, param: &str) -> bool {
        self.status == 400 && self.param == param
    }

    /// Whether it had reasoning encrypted for another account, which the API cannot read.
    pub fn is_unreadable_reasoning(&self) -> bool {
        self.status == 400 && self.code == "invalid_encrypted_content"
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.status, self.code.as_str()) {
            (401, _) => f.write_str("a API da OpenAI recusou a chave (401): confira se ela está ativa e é do projeto certo")?,
            (403, _) => f.write_str("a API da OpenAI negou o acesso (403)")?,
            (_, "model_not_found") => f.write_str("esta chave não dá acesso ao modelo escolhido")?,
            (_, "context_length_exceeded") => f.write_str("a conversa não cabe mais neste modelo: comece uma nova")?,
            (_, code) if OUT_OF_CREDIT.contains(&code) => f.write_str("a conta da OpenAI está sem saldo ou atingiu o limite de gastos")?,
            (status, _) => write!(f, "a API da OpenAI respondeu {status}")?,
        }
        if !self.message.is_empty() {
            write!(f, ": {}", self.message)?;
        }
        if !self.request_id.is_empty() {
            write!(f, " [{}]", self.request_id)?;
        }
        Ok(())
    }
}

impl std::error::Error for Refusal {}

/// How long the API asks to wait, or a growing time when it does not say. `None`: do not retry.
fn retry_delay(headers: &HeaderMap, attempt: u32) -> Option<Duration> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::trim);
    if header("x-should-retry") == Some("false") {
        return None;
    }
    let millis = header("retry-after-ms").and_then(|v| v.parse::<u64>().ok());
    let wait = match (millis, header("retry-after")) {
        (Some(millis), _) => Duration::from_millis(millis),
        // It can also be a date. Coming back too early is worse than letting the user decide.
        (None, Some(seconds)) => Duration::from_secs(seconds.parse().ok()?),
        (None, None) => Duration::from_millis((1000 << attempt) + rand::random::<u64>() % 1000),
    };
    (wait <= MAX_WAIT).then_some(wait)
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn the_wait_is_the_one_the_api_asks_for() {
        let delay = |headers: &[(&'static str, &'static str)], attempt| {
            let mut map = HeaderMap::new();
            for (name, value) in headers {
                map.insert(*name, HeaderValue::from_static(value));
            }
            retry_delay(&map, attempt)
        };
        let seconds = |s| Some(Duration::from_secs(s));
        assert_eq!(delay(&[("retry-after", "7")], 0), seconds(7));
        assert_eq!(delay(&[("retry-after-ms", "2000"), ("retry-after", "7")], 0), seconds(2));
        assert_eq!(delay(&[("retry-after-ms", "soon"), ("retry-after", "7")], 0), seconds(7));
        assert_eq!(delay(&[("retry-after", "7"), ("x-should-retry", "false")], 0), None);
        assert_eq!(delay(&[("retry-after", "3600")], 0), None);
        assert_eq!(delay(&[("retry-after", "Fri, 01 Jan 2027 00:00:00 GMT")], 0), None);
        for (attempt, base) in [(0, 1000), (1, 2000)] {
            let wait = delay(&[], attempt).unwrap().as_millis();
            assert!((base..base + 1000).contains(&wait), "{wait}");
        }
    }

    #[test]
    fn no_text_from_the_api_carries_a_key() {
        let client = Client::at("http://127.0.0.1:1", "secret-key").unwrap();
        let text = client.redact("Bad secret-key, or \"sk-proj-ab**yz\" in this task-based request");
        assert_eq!(text, "Bad …, or … in this task-based request");
        assert_eq!(client.redact(&"é".repeat(900)).chars().count(), MAX_MESSAGE_CHARS);
    }
}

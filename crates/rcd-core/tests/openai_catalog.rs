//! The OpenAI client and its model catalog against a local server that follows a script. The
//! pages in `fixtures/openai/models.json` have the format of `GET /v1/models`; the IDs in them
//! that this app does not use are partly made up.

use std::time::Duration;

use rcd_core::agent::openai::models::{known, DEFAULT_MODEL, MAX_OUTPUT_TOKENS};
use rcd_core::agent::openai::{Client, API_URL};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;

mod support {
    pub mod http;
}

use support::http::fake_api;

const KEY: &str = "sk-proj-Synthetic-0123456789";

/// The requests answered so far.
fn received(requests: &mut UnboundedReceiver<(String, Value)>) -> Vec<(String, Value)> {
    std::iter::from_fn(|| requests.try_recv().ok()).collect()
}

fn page(ids: &[&str], last_id: &str, has_more: bool) -> (u16, String) {
    let data: Vec<Value> = ids.iter().map(|id| json!({ "id": id, "object": "model" })).collect();
    let page = json!({ "object": "list", "data": data, "last_id": last_id, "has_more": has_more });
    (200, page.to_string())
}

fn refusal(status: u16, kind: &str, code: &str) -> (u16, String) {
    let message = format!("Refused {KEY} here.");
    let error = json!({ "error": { "message": message, "type": kind, "param": null, "code": code } });
    (status, error.to_string())
}

#[tokio::test]
async fn the_catalog_has_the_models_both_sides_know() {
    let pages: Vec<Value> = serde_json::from_str(include_str!("fixtures/openai/models.json")).unwrap();
    let (url, mut requests) = fake_api(pages.iter().map(|page| (200, page.to_string())).collect()).await;
    let models = Client::at(&url, KEY).unwrap().models().await.unwrap();
    let names: Vec<&str> = models.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["GPT-6.3 Astra", "GPT-5.4"], "in the app's order, once each");
    assert!(models[0].accepts_effort("max") && !models[0].accepts_effort("none"));
    assert!(models[1].accepts_effort("none") && !models[1].accepts_effort("max"));

    let requests = received(&mut requests);
    let paths = ["get /v1/models ", "get /v1/models?after=gpt-image-2.6-flare "];
    assert_eq!(requests.len(), paths.len());
    for ((head, body), path) in requests.iter().zip(paths) {
        assert!(head.starts_with(path), "{head}");
        let key = format!("authorization: bearer {}", KEY.to_ascii_lowercase());
        assert!(head.contains(&key), "{head}");
        assert_eq!(*body, Value::Null, "nothing is generated");
    }
}

#[tokio::test]
async fn a_repeated_cursor_ends_the_list() {
    let pages = vec![page(&["gpt-5.5"], "same", true), page(&["gpt-5.2"], "same", true)];
    let (url, mut requests) = fake_api(pages).await;
    let models = Client::at(&url, KEY).unwrap().models().await.unwrap();
    assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-5.5", "gpt-5.2"]);
    assert_eq!(received(&mut requests).len(), 2);
}

#[tokio::test]
async fn an_answer_without_usable_models_is_explained() {
    for (reply, expected) in [
        (page(&["whisper-1", "gpt-5.4-unknown"], "whisper-1", false), "nenhum modelo"),
        ((200, "<html>".to_string()), "não é a lista de modelos"),
        ((200, "{}".to_string()), "não é a lista de modelos"),
    ] {
        let (url, _requests) = fake_api(vec![reply]).await;
        let error = Client::at(&url, KEY).unwrap().models().await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[tokio::test]
async fn only_a_passing_refusal_is_repeated() {
    let busy = || refusal(429, "rate_limit_error", "rate_limit_exceeded");
    let overloaded = || refusal(503, "service_unavailable_error", "server_is_overloaded");
    let good = || page(&[DEFAULT_MODEL], DEFAULT_MODEL, false);
    let mut cases = vec![
        (vec![busy(), overloaded(), good()], true, 3),
        (vec![busy(), busy(), busy(), good()], false, 3),
        (vec![(503, "busy".to_string()), good()], false, 1),
    ];
    for (status, kind, code) in [
        (401, "invalid_request_error", "invalid_api_key"),
        (403, "invalid_request_error", "misalignment_policy_violation"),
        (429, "insufficient_quota", "insufficient_quota"),
        (429, "insufficient_quota", "credit_balance_exhausted"),
        (500, "server_error", "server_error"),
    ] {
        cases.push((vec![refusal(status, kind, code), good()], false, 1));
    }
    for (replies, accepted, sent) in cases {
        let case = replies[0].1.clone();
        let (url, mut requests) = fake_api(replies).await;
        let answer = Client::at(&url, KEY).unwrap().models().await;
        assert_eq!(answer.is_ok(), accepted, "{case}");
        assert_eq!(received(&mut requests).len(), sent, "{case}");
        if let Err(error) = answer {
            let shown = format!("{error:#} {error:?} {error:#?}");
            assert!(!shown.contains("Synthetic"), "{shown}");
        }
    }
}

#[tokio::test]
async fn refusals_say_what_to_do() {
    for (reply, expected) in [
        (refusal(401, "invalid_request_error", "invalid_api_key"), "recusou a chave"),
        (refusal(403, "invalid_request_error", "unsupported_country"), "negou o acesso"),
        (refusal(404, "invalid_request_error", "model_not_found"), "não dá acesso ao modelo"),
        (refusal(400, "invalid_request_error", "context_length_exceeded"), "não cabe mais"),
        (refusal(429, "insufficient_quota", "project_spend_limit_exceeded"), "sem saldo"),
        ((500, String::new()), "respondeu 500"),
    ] {
        let (url, _requests) = fake_api(vec![reply]).await;
        let error = Client::at(&url, KEY).unwrap().models().await.unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[tokio::test]
async fn a_redirect_does_not_take_the_key_elsewhere() {
    let elsewhere = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/v1/models", elsewhere.local_addr().unwrap());
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    let served = tokio::spawn(async move {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let reply = format!("HTTP/1.1 307 Moved\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(reply.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    let error = Client::at(&url, KEY).unwrap().models().await.unwrap_err();
    assert!(error.to_string().contains("respondeu 307"), "{error}");
    served.await.unwrap();
    let followed = tokio::time::timeout(Duration::from_millis(200), elsewhere.accept()).await;
    assert!(followed.is_err(), "the redirect was followed");
}

#[test]
fn the_client_keeps_its_key_to_itself() {
    let client = Client::new(&format!(" {KEY}\n")).unwrap();
    assert_eq!(format!("{client:?}"), format!("Client({API_URL})"));
    for key in ["", "  ", "sk-with space", "sk-with\nline", "sk-ç"] {
        let error = Client::new(key).unwrap_err().to_string();
        assert!(error.contains("caracteres inválidos") && !error.contains("sk-"), "{error}");
    }
}

#[test]
fn known_models_leave_room_for_the_answer() {
    let model = known(DEFAULT_MODEL).unwrap();
    assert_eq!(model.max_input(), 922_000);
    assert_eq!(model.max_input() + MAX_OUTPUT_TOKENS, model.context_window);
    assert_eq!(known("gpt-5.4-mini").unwrap().max_input(), 272_000);
    assert!(known("gpt-image-2.6-flare").is_none());
}

//! The ChatGPT account the CLI is signed in with, and signing in. The tokens stay with the CLI, in
//! the `CODEX_HOME` it was given; this app never asks for them.

use anyhow::{bail, Result};
use serde_json::{json, Value};

use super::transport::{redact, Connection, Incoming};
use super::Refusal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub email: Option<String>,
    /// `plus`, `pro`, `business`...
    pub plan: Option<String>,
    /// The workspace's name.
    pub workspace: Option<String>,
    user_id: Option<String>,
    workspace_id: Option<String>,
}

impl Account {
    /// From `account/read`. A key or another provider's login is not a ChatGPT account.
    pub(super) fn parse(answer: &Value) -> Option<Self> {
        let account = &answer["account"];
        if account["type"] != "chatgpt" {
            return None;
        }
        let text = |value: &Value| value.as_str().map(String::from);
        Some(Self {
            email: text(&account["email"]),
            plan: text(&account["planType"]),
            workspace: text(&account["workspaceName"]),
            user_id: text(&answer["userId"]),
            workspace_id: text(&answer["workspaceRouting"]["chatgptAccountId"]),
        })
    }

    /// Whether both are the same user in the same workspace, by what both answers tell: the CLI
    /// may learn the IDs after its first answer.
    pub(super) fn same(&self, other: &Self) -> bool {
        let differ = |a: &Option<String>, b: &Option<String>| a.is_some() && b.is_some() && a != b;
        !differ(&self.email, &other.email) && !differ(&self.user_id, &other.user_id) && !differ(&self.workspace_id, &other.workspace_id)
    }
}

/// Parameters of `account/read`. Renewing the login is up to the CLI.
pub(super) fn read_params() -> Value {
    json!({ "refreshToken": false })
}

pub(super) async fn read(conn: &mut Connection) -> Result<Option<Account>> {
    Ok(Account::parse(&conn.request("account/read", read_params()).await?))
}

pub(super) async fn signed_in(conn: &mut Connection) -> Result<Account> {
    Ok(read(conn).await?.ok_or(Refusal::SignedOut)?)
}

/// A sign-in under way: the user finishes it in the browser, at `url`. The CLI receives the answer
/// from the browser and saves the login. Dropping it gives up.
pub struct Login {
    conn: Connection,
    id: String,
    url: String,
    /// The user is done; what is left is asking who signed in.
    completed: bool,
}

impl Login {
    pub(super) async fn start(mut conn: Connection) -> Result<Self> {
        let answer = conn.request("account/login/start", json!({ "type": "chatgpt" })).await?;
        let (Some(id), Some(url)) = (answer["loginId"].as_str(), answer["authUrl"].as_str()) else {
            bail!("o Codex CLI não informou o endereço para entrar");
        };
        if !official(url) {
            bail!("o Codex CLI indicou um endereço de login que não é da OpenAI; o login foi cancelado");
        }
        Ok(Self {
            id: id.to_string(),
            url: url.to_string(),
            conn,
            completed: false,
        })
    }

    /// The page to open in the user's browser.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Waits for the user, for as long as the CLI does (ten minutes), and says who signed in.
    /// Dropping the future does not cancel the login: it can be called again, or `cancel`.
    pub async fn wait(&mut self) -> Result<Account> {
        while !self.completed {
            match self.conn.recv().await? {
                Incoming::Notification { method, params } if method == "account/login/completed" => {
                    if params["loginId"] != self.id.as_str() {
                        continue;
                    }
                    if params["success"] != true {
                        let error = redact(params["error"].as_str().unwrap_or("sem detalhes"));
                        bail!("o login no ChatGPT não foi concluído: {error}");
                    }
                    self.completed = true;
                }
                Incoming::Request { id, method, .. } => self.conn.refuse(id, &method)?,
                _ => {}
            }
        }
        signed_in(&mut self.conn).await
    }

    pub async fn cancel(mut self) -> Result<()> {
        let answer = self.conn.request("account/login/cancel", json!({ "loginId": self.id })).await;
        self.conn.close().await;
        answer.map(|_| ())
    }

    /// Ends the process after `wait`, letting it finish saving the login.
    pub async fn finish(self) {
        self.conn.close().await;
    }
}

/// Only OpenAI's own pages are opened for a sign-in.
fn official(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    let ours = |domain: &str| host.strip_suffix(domain).is_some_and(|sub| sub.is_empty() || sub.ends_with('.'));
    url.scheme() == "https" && (ours("openai.com") || ours("chatgpt.com"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_chatgpt_login_is_an_account() {
        for account in [json!(null), json!({ "type": "apiKey" }), json!({ "type": "amazonBedrock" })] {
            assert_eq!(Account::parse(&json!({ "account": account, "requiresOpenaiAuth": true })), None);
        }
        let read = |email: &str, workspace: Value| {
            let account = json!({ "type": "chatgpt", "email": email, "planType": "plus", "workspaceName": null });
            Account::parse(&json!({ "account": account, "userId": "u", "workspaceRouting": workspace })).unwrap()
        };
        let first = read("a@example.com", Value::Null);
        let routed = read("a@example.com", json!({ "chatgptAccountId": "w1" }));
        assert!(first.same(&routed), "the workspace came later");
        assert!(!routed.same(&read("a@example.com", json!({ "chatgptAccountId": "w2" }))));
        assert!(!first.same(&read("b@example.com", Value::Null)));
    }

    #[test]
    fn sign_in_pages_are_openai_s() {
        for url in ["https://auth.openai.com/oauth/authorize?x=1", "https://chatgpt.com/auth"] {
            assert!(official(url), "{url}");
        }
        for url in ["http://openai.com/", "https://openai.com.evil.example/", "https://notopenai.com/"] {
            assert!(!official(url), "{url}");
        }
    }
}

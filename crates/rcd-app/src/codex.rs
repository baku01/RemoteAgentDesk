//! The Codex CLI in the app: what the last check found, and signing in to the ChatGPT account it
//! uses. The CLI does the signing in, and keeps the login in this app's own folder.

use gpui::{div, prelude::*, px, AnyElement, Context, WeakEntity};
use rcd_core::agent::codex::{self, Refusal};
use rcd_core::agent::Backend;
use tokio::sync::oneshot;

use crate::home::{error_line, hint};
use crate::theme::{self, color};
use crate::ui::Ellipsis as _;
use crate::workspace::{button, Workspace};

/// A sign-in, which the user finishes in the browser.
pub enum CodexLogin {
    Idle,
    /// Why the last one did not work.
    Failed(String),
    Waiting {
        /// The page to open, once the CLI tells it.
        page: Option<String>,
        /// Dropping it gives up.
        _cancel: oneshot::Sender<()>,
    },
}

impl Workspace {
    /// Why the last check says this service cannot be used, when the CLI is what refuses.
    pub fn codex_refusal(&self) -> Option<&Refusal> {
        self.service_error.as_ref()?.downcast_ref()
    }

    /// Whether an account is what is missing.
    pub fn codex_signed_out(&self) -> bool {
        let waiting = matches!(self.codex_login, CodexLogin::Waiting { .. });
        !waiting && self.codex_refusal() == Some(&Refusal::SignedOut)
    }

    /// The color of the dot, and the state in a few words.
    pub fn codex_state(&self) -> (u32, String) {
        if matches!(self.codex_login, CodexLogin::Waiting { .. }) {
            return (theme::YELLOW, "Codex CLI: aguardando login".into());
        }
        if self.check_after_turn {
            return (theme::YELLOW, "Codex CLI: verificação ao fim da resposta".into());
        }
        state(self.service_online, self.service_version.as_deref(), self.codex_refusal())
    }

    /// Asks the CLI for the sign-in page, opens it and waits, all off the window's thread.
    pub fn sign_in_to_codex(&mut self, cx: &mut Context<Self>) {
        if matches!(self.codex_login, CodexLogin::Waiting { .. }) {
            return;
        }
        let attempt = self.login_attempt.advance();
        let config = self.agent_config();
        let (cancel, cancelled) = oneshot::channel();
        let (tell, told) = oneshot::channel();
        let work = self.rt.spawn(codex::sign_in(config, tell, cancelled));
        self.codex_login = CodexLogin::Waiting {
            page: None,
            _cancel: cancel,
        };
        cx.spawn(async move |this: WeakEntity<Self>, cx| {
            if let Ok(url) = told.await {
                let _ = this.update(cx, |this, cx| {
                    if this.login_attempt != attempt {
                        return;
                    }
                    if let CodexLogin::Waiting { page, .. } = &mut this.codex_login {
                        cx.open_url(&url);
                        *page = Some(url);
                        cx.notify();
                    }
                });
            }
            let result = work.await.unwrap_or_else(|e| Err(e.into()));
            let _ = this.update(cx, |this, cx| {
                this.login_ended();
                if this.login_attempt != attempt {
                    // Given up, but the user may have been faster in the browser.
                    let waiting = matches!(this.codex_login, CodexLogin::Waiting { .. });
                    if worth_checking(waiting, this.agent_config().backend) {
                        this.check_service(cx);
                    }
                    return;
                }
                match result {
                    Ok(()) => {
                        this.codex_login = CodexLogin::Idle;
                        let answering = this.turn_holds_check(Backend::CodexCli);
                        this.show_toast(connected(answering), theme::GREEN, cx);
                    }
                    Err(e) => this.codex_login = CodexLogin::Failed(sentence(&format!("{e:#}"))),
                }
                this.check_service(cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Gives up the sign-in under way, if any, and forgets how the last one ended.
    pub fn cancel_codex_login(&mut self, cx: &mut Context<Self>) {
        self.login_attempt.advance();
        self.codex_login = CodexLogin::Idle;
        cx.notify();
    }

    fn open_codex_page(&self, cx: &Context<Self>) {
        if let CodexLogin::Waiting { page: Some(page), .. } = &self.codex_login {
            cx.open_url(page);
        }
    }

    /// The account in use, or what is missing and the way to solve it here.
    pub fn render_codex_account(&self, cx: &Context<Self>) -> AnyElement {
        let body = div().flex().flex_col().gap(px(8.));
        let row = div().flex().flex_wrap().items_center().gap(px(8.));
        let failed = match &self.codex_login {
            CodexLogin::Idle => None,
            CodexLogin::Failed(reason) => Some(reason.clone()),
            CodexLogin::Waiting { page, .. } => {
                let told = if page.is_some() {
                    "Entre na sua conta ChatGPT na página que abriu no navegador."
                } else {
                    "Abrindo a página de login…"
                };
                let again = page.is_some().then(|| {
                    let open = cx.listener(|this, _, _, cx| this.open_codex_page(cx));
                    button("codex-page", "Abrir de novo", false).on_click(open)
                });
                let cancel = cx.listener(|this, _, _, cx| this.cancel_codex_login(cx));
                let cancel = button("codex-cancel", "Cancelar", false).on_click(cancel);
                return body.child(hint(told)).child(row.children(again).child(cancel)).into_any_element();
            }
        };
        let body = body.when_some(failed, |d, reason| d.child(error_line(reason)));
        let sign_in = |label: &'static str, primary| {
            let sign_in = cx.listener(|this, _, _, cx| this.sign_in_to_codex(cx));
            button("codex-sign-in", label, primary).on_click(sign_in)
        };
        if let Some(account) = &self.service_account {
            let label = account_label(account.email.as_deref(), account.plan.as_deref());
            let label = div()
                .flex_1()
                .min_w_0()
                .ellipsis()
                .text_size(theme::UI_SMALL)
                .text_color(color(theme::TEXT))
                .child(label);
            return body
                .child(row.child(label).child(sign_in("Trocar de conta", false)))
                .into_any_element();
        }
        let reason = self.service_error.as_ref().map(|e| sentence(&format!("{e:#}")));
        let can_sign_in = reason.is_some() && signing_in_helps(self.codex_refusal());
        body.children(reason.map(hint))
            .when(can_sign_in, |d| d.child(row.child(sign_in("Entrar com o ChatGPT", true))))
            .into_any_element()
    }
}

/// What the user is told when a sign-in works. The turn under way is not stopped for it.
fn connected(answering: bool) -> &'static str {
    if answering {
        "Conta ChatGPT conectada. A resposta em andamento termina na conta anterior."
    } else {
        "Conta ChatGPT conectada"
    }
}

/// When a sign-in that was given up ends: unless another one is under way, which has a check of its
/// own at the end, or the service is another by now.
fn worth_checking(waiting: bool, backend: Backend) -> bool {
    !waiting && backend == Backend::CodexCli
}

/// `online` is `None` during a check. `refusal` is why it is not.
fn state(online: Option<bool>, version: Option<&str>, refusal: Option<&Refusal>) -> (u32, String) {
    match (online, refusal) {
        (None, _) => (theme::YELLOW, "Verificando o Codex CLI…".into()),
        (Some(true), _) => {
            let version = version.map(|v| format!(" {v}")).unwrap_or_default();
            (theme::GREEN, format!("Codex CLI{version} pronto"))
        }
        (_, Some(Refusal::NotInstalled | Refusal::Shim(_))) => (theme::RED, "Codex CLI não encontrado".into()),
        (_, Some(Refusal::Outdated(_))) => (theme::RED, "Codex CLI: versão antiga".into()),
        (_, Some(Refusal::SignedOut)) => (theme::YELLOW, "Codex CLI: falta entrar na conta".into()),
        _ => (theme::RED, "Codex CLI: indisponível".into()),
    }
}

/// Not when the program itself is the problem.
fn signing_in_helps(refusal: Option<&Refusal>) -> bool {
    !matches!(
        refusal,
        Some(Refusal::NotInstalled | Refusal::Shim(_) | Refusal::Outdated(_) | Refusal::WrongHome)
    )
}

/// `ana@example.com, plano Plus`.
fn account_label(email: Option<&str>, plan: Option<&str>) -> String {
    let email = email.unwrap_or("Conta ChatGPT conectada");
    match plan.filter(|plan| *plan != "unknown") {
        Some(plan) => format!("{email}, plano {}", capitalized(plan)),
        None => email.into(),
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).collect()
}

/// The errors of `rcd_core` are written to follow others: this one stands alone.
pub fn sentence(error: &str) -> String {
    let end = if error.ends_with(['.', '!', '?']) { "" } else { "." };
    format!("{}{end}", capitalized(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_says_what_is_missing() {
        assert_eq!(state(None, None, None).0, theme::YELLOW);
        let ready = state(Some(true), Some("0.180.0"), None);
        assert_eq!(ready, (theme::GREEN, "Codex CLI 0.180.0 pronto".into()));
        for (refusal, said, helps) in [
            (Some(Refusal::NotInstalled), "não encontrado", false),
            (Some(Refusal::Outdated("0.1.0".into())), "versão antiga", false),
            (Some(Refusal::WrongHome), "indisponível", false),
            (Some(Refusal::SignedOut), "falta entrar", true),
            (None, "indisponível", true),
        ] {
            let (_, text) = state(Some(false), None, refusal.as_ref());
            assert!(text.contains(said), "{text}");
            assert_eq!(signing_in_helps(refusal.as_ref()), helps, "{text}");
        }
    }

    #[test]
    fn an_answer_under_way_stays_with_the_account_before() {
        assert!(connected(true).contains("termina na conta anterior"));
        assert!(!connected(false).contains("anterior"));
    }

    #[test]
    fn a_sign_in_given_up_is_checked_when_it_ends() {
        assert!(worth_checking(false, Backend::CodexCli));
        assert!(!worth_checking(true, Backend::CodexCli), "the next one will be");
        assert!(!worth_checking(false, Backend::OpenAi));
    }

    #[test]
    fn the_account_is_shown_with_its_plan() {
        let email = Some("ana@example.com");
        assert_eq!(account_label(email, Some("plus")), "ana@example.com, plano Plus");
        assert_eq!(account_label(email, Some("unknown")), "ana@example.com");
        assert_eq!(account_label(None, None), "Conta ChatGPT conectada");
    }

    #[test]
    fn errors_become_sentences() {
        assert_eq!(sentence("é preciso entrar"), "É preciso entrar.");
        assert_eq!(sentence("Tente de novo."), "Tente de novo.");
        assert_eq!(sentence(""), ".");
    }
}

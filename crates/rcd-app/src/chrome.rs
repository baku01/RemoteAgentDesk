//! The window chrome: the title bar on top and the status bar at the bottom.

use gpui::{div, prelude::*, px, Context, FontWeight, MouseButton, SharedString, Window, WindowControlArea};

use crate::codex::sentence;
use crate::icons::{icon, Icon};
use crate::menus::{access_color, access_icon};
use crate::theme::{self, color};
use crate::ui::{badge, pulse_dot, shortcut, spinner, status_item, tooltip, Ellipsis as _};
use crate::workspace::{header_button, ConnectState, UpdateState, Workspace};
use rcd_core::agent::Backend;
use rcd_core::protocol::Access;

/// Room for the traffic lights, which macOS draws over the start of the bar.
const TRAFFIC_LIGHTS: f32 = 80.;

impl Workspace {
    pub fn render_title_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, detail, dot, live, screen_active, remote_os): (SharedString, Option<String>, Option<u32>, bool, bool, String) =
            match &self.connect {
                ConnectState::Connected(r) => (
                    r.info.name.clone().into(),
                    Some(format!(
                        "ID {} · {}",
                        rcd_core::identity::format_id(&r.info.id),
                        r.session.path().label()
                    )),
                    Some(if r.closed.is_some() { theme::RED } else { theme::GREEN }),
                    r.closed.is_none(),
                    r.info.screen && r.closed.is_none(),
                    r.info.os.clone(),
                ),
                ConnectState::Connecting { .. } => ("Conectando…".into(), None, Some(theme::YELLOW), false, false, String::new()),
                ConnectState::Idle { .. } => ("RemoteAgentDesk".into(), None, None, false, false, String::new()),
            };
        let connected = self.remote().is_some();
        let access_badge = live.then_some(self.access).filter(|a| *a != Access::default());

        div()
            .id("title-bar")
            .flex()
            .flex_none()
            .items_center()
            .w_full()
            .h(theme::TITLE_BAR_HEIGHT)
            .bg(color(theme::BAR))
            .border_b_1()
            .border_color(color(theme::BORDER))
            .window_control_area(WindowControlArea::Drag)
            .when(cfg!(target_os = "macos"), |bar| {
                bar.on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, _| this.title_bar_pressed = true))
                    .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.title_bar_pressed = false))
                    .on_mouse_down_out(cx.listener(|this, _, _, _| this.title_bar_pressed = false))
                    .on_mouse_move(cx.listener(|this, _, window, _| {
                        if std::mem::take(&mut this.title_bar_pressed) {
                            window.start_window_move();
                        }
                    }))
                    .on_click(|event, window, _| {
                        if event.click_count() == 2 {
                            window.titlebar_double_click();
                        }
                    })
            })
            .pl(px(if cfg!(target_os = "macos") { TRAFFIC_LIGHTS } else { 12. }))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .gap(px(8.))
                    .child(icon(Icon::Logo, color(theme::TEXT_BRIGHT)).size(px(15.)))
                    .when_some(dot, |d, c| {
                        if live {
                            d.child(pulse_dot("conn-live", px(7.), c))
                        } else {
                            d.child(div().size(px(7.)).flex_none().rounded_full().bg(color(c)))
                        }
                    })
                    .child(
                        div()
                            .min_w_0()
                            .ellipsis()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(color(theme::TEXT_BRIGHT))
                            .child(title),
                    )
                    .when_some(detail, |d, text| {
                        d.child(
                            div()
                                .min_w_0()
                                .ellipsis()
                                .text_size(theme::UI_SMALL)
                                .text_color(color(theme::DIM))
                                .child(text),
                        )
                    })
                    .when(screen_active, |d| {
                        d.child(
                            badge(
                                Some(Icon::Monitor),
                                "Tela ativa",
                                theme::YELLOW,
                                theme::WARNING_BG,
                                Some(theme::YELLOW),
                            )
                            .id("title-screen-badge")
                            .occlude()
                            .tooltip(tooltip(
                                "O computador remoto liberou a tela ao aceitar esta sessão. Ele pode retirar o acesso \
                                 a qualquer momento, e versões antigas do app não avisam aqui.",
                            )),
                        )
                    })
                    .when_some(access_badge, |d, mode| {
                        let (fg, bg) = match mode {
                            Access::ReadOnly => (access_color(mode), theme::ADDED_BG),
                            _ => (access_color(mode), theme::HOVER),
                        };
                        d.child(
                            badge(Some(access_icon(mode)), mode.label(), fg, bg, Some(fg))
                                .id("title-access-badge")
                                .occlude()
                                .tooltip(tooltip(format!("Modo de acesso: {}", mode.description(&remote_os)))),
                        )
                    }),
            )
            .when(connected, |bar| bar.child(self.render_session_controls(cx)))
            .when(cfg!(target_os = "windows"), |bar| bar.child(windows_caption_buttons(window)))
            .when(!cfg!(target_os = "windows"), |bar| bar.pr(px(10.)))
    }

    /// What a session offers: its terminal, leaving it, and which panes show.
    fn render_session_controls(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let closed = self.remote().is_some_and(|r| r.closed.is_some());
        let (editor, files) = (self.panels.editor, self.panels.files);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .pr(px(4.))
            .occlude()
            .when(!closed, |d| {
                d.child(
                    header_button("open-terminal", Icon::Terminal, "Terminal")
                        .tooltip(tooltip(format!("Abrir o terminal remoto  {}", shortcut("j"))))
                        .on_click(cx.listener(|this, _, window, cx| this.open_terminal(window, cx))),
                )
            })
            .child(
                header_button("disconnect", Icon::Unplug, if closed { "Fechar" } else { "Desconectar" })
                    .tooltip(tooltip("Encerrar o acesso a este computador"))
                    .on_click(cx.listener(|this, _, _, cx| this.disconnect(cx))),
            )
            .child(div().w(px(1.)).h(px(16.)).mx(px(4.)).bg(color(theme::BORDER)))
            .child(
                pane_toggle("toggle-editor", Icon::Code, "Editor", editor)
                    .tooltip(tooltip(format!(
                        "{} os arquivos abertos e o terminal  {}",
                        if editor { "Ocultar" } else { "Mostrar" },
                        shortcut("e")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_editor(cx))),
            )
            .child(
                pane_toggle("toggle-files", Icon::Panel, "Arquivos", files)
                    .tooltip(tooltip(format!(
                        "{} a árvore de arquivos remotos  {}",
                        if files { "Ocultar" } else { "Mostrar" },
                        shortcut("b")
                    )))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_files(cx))),
            )
    }

    // ---------------------------------------------------------------------------------------
    // Status bar

    pub fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (machine, state): (String, &str) = match &self.connect {
            ConnectState::Connected(r) if r.closed.is_some() => (r.info.name.clone(), "Sessão encerrada"),
            ConnectState::Connected(r) if r.running => (r.info.name.clone(), "IA trabalhando"),
            ConnectState::Connected(r) if self.saving() => (r.info.name.clone(), "Salvando…"),
            ConnectState::Connected(r) => (r.info.name.clone(), "Conectado"),
            ConnectState::Connecting { .. } => (rcd_core::identity::machine_name(), "Conectando"),
            ConnectState::Idle { .. } => (rcd_core::identity::machine_name(), "Este computador"),
        };
        let running = self.remote().is_some_and(|r| r.running);

        div()
            .flex()
            .flex_none()
            .items_center()
            .flex_wrap()
            .min_h(theme::STATUS_HEIGHT)
            .px(px(10.))
            .py(px(2.))
            .gap(px(8.))
            .bg(color(theme::BAR))
            .border_t_1()
            .border_color(color(theme::BORDER))
            .text_size(theme::UI_SMALL)
            .text_color(color(theme::MUTED))
            .child(icon(Icon::Monitor, color(theme::MUTED)).size(px(13.)))
            .child(div().max_w(px(160.)).ellipsis().text_color(color(theme::TEXT)).child(machine))
            .child(div().flex_none().whitespace_nowrap().text_color(color(theme::DIM)).child(state))
            .when_some(self.hosting.as_ref(), |d, who| {
                let screen = self.hosting_screen;
                d.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(5.))
                        .ml(px(6.))
                        .pl(px(7.))
                        .pr(px(3.))
                        .h(px(22.))
                        .rounded(px(5.))
                        .bg(color(theme::WARNING_BG))
                        .border_1()
                        .border_color(color(theme::YELLOW))
                        .text_color(color(theme::YELLOW))
                        .child(icon(Icon::Shield, color(theme::YELLOW)).size(px(12.)))
                        .child(div().max_w(px(140.)).ellipsis().child(format!("{who} acessando")))
                        .when(screen, |d| {
                            d.child(pulse_dot("status-screen-pulse", px(6.), theme::YELLOW)).child(
                                status_item("status-stop-screen", false)
                                    .h(px(18.))
                                    .px(px(5.))
                                    .text_color(color(theme::TEXT_BRIGHT))
                                    .tooltip(tooltip("Retirar controle da tela mantendo a sessão ativa"))
                                    .child(icon(Icon::Stop, color(theme::YELLOW)).size(px(10.)))
                                    .child("Retirar tela")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop_screen_control(cx))),
                            )
                        })
                        .child(
                            status_item("status-end-hosting", false)
                                .h(px(18.))
                                .px(px(5.))
                                .text_color(color(theme::RED))
                                .tooltip(tooltip("Encerrar o acesso remoto neste computador"))
                                .child(icon(Icon::Unplug, color(theme::RED)).size(px(11.)))
                                .child("Encerrar")
                                .on_click(cx.listener(|this, _, _, cx| this.end_hosting(cx))),
                        ),
                )
            })
            .child(self.status_details())
            .when(running, |d| d.child(spinner("running", px(13.), theme::ACCENT)))
            .child(self.render_service_status(cx))
            .child(self.render_network_status())
            .child(self.render_update_status(cx))
    }

    fn status_details(&self) -> impl IntoElement {
        let cursor = self.active_editor_cursor();
        let usage = self
            .remote()
            .map(|r| r.conversation_usage)
            .filter(|u| u.total_input() + u.output > 0);
        div()
            .flex()
            .flex_1()
            .min_w(px(if cursor.is_some() || usage.is_some() { 100. } else { 0. }))
            .items_center()
            .justify_end()
            .gap(px(8.))
            .when_some(cursor, |d, (line, col)| {
                let position = format!("Lin {line}, Col {col}");
                d.child(
                    div()
                        .id("status-position")
                        .min_w_0()
                        .ellipsis()
                        .px(px(6.))
                        .font_family(theme::code_family())
                        .text_size(px(11.5))
                        .text_color(color(theme::MUTED))
                        .tooltip(tooltip(position.clone()))
                        .child(position),
                )
            })
            .when_some(usage, |d, u| {
                let input = u.total_input();
                let cached = (u.cache_read * 100)
                    .checked_div(input)
                    .map(|p| format!(" ({p}% do cache)"))
                    .unwrap_or_default();
                let label = usage_label(input, u.output);
                let tip = format!(
                    "Uso acumulado nesta conversa: {}{cached} e {} de saída.",
                    crate::thread::input_tokens(input),
                    crate::thread::tokens(u.output)
                );
                d.child(
                    div()
                        .id("status-usage")
                        .flex()
                        .min_w_0()
                        .items_center()
                        .gap(px(4.))
                        .px(px(6.))
                        .h(px(20.))
                        .rounded(px(4.))
                        .whitespace_nowrap()
                        .bg(color(theme::BG))
                        .border_1()
                        .border_color(color(theme::BORDER))
                        .font_family(theme::code_family())
                        .text_size(px(11.))
                        .text_color(color(theme::MUTED))
                        .tooltip(tooltip(tip))
                        .child(icon(Icon::Sparkle, color(theme::DIM)).size(px(10.)))
                        .child(div().min_w_0().ellipsis().child(label)),
                )
            })
    }

    fn render_service_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let config = self.agent_config();
        let name = config.backend.name();
        let api = matches!(config.backend, Backend::Anthropic | Backend::OpenAi);
        let codex = config.backend == Backend::CodexCli;
        let checking = self.reading_key() || (self.service_online.is_none() && config.problem().is_none());
        let (dot, label): (u32, SharedString) = match (api, self.service_online) {
            _ if self.reading_key() => (theme::YELLOW, format!("{name}…").into()),
            _ if config.blocked().is_some() => (theme::RED, "IA indisponível".into()),
            _ if codex => {
                let (dot, text) = self.codex_state();
                (dot, text.into())
            }
            (false, Some(true)) => (theme::GREEN, "Claude Code".into()),
            (false, Some(false)) => (theme::RED, "Sem Claude Code".into()),
            (false, None) => (theme::YELLOW, "Claude Code…".into()),
            (true, _) if config.api().is_none() => (theme::YELLOW, format!("{name} sem chave").into()),
            (true, Some(true)) => (theme::GREEN, name.into()),
            (true, Some(false)) => (theme::RED, format!("{name} indisponível").into()),
            (true, None) => (theme::YELLOW, format!("{name}…").into()),
        };
        let tip = if let Some(reason) = config.blocked() {
            reason.to_string()
        } else if codex && self.codex_signed_out() {
            "O Codex CLI precisa da sua conta ChatGPT. Clique para entrar com ela no navegador.".to_string()
        } else if let Some(error) = self.service_error.as_ref().filter(|_| codex) {
            format!("{} Clique para verificar de novo.", sentence(&format!("{error:#}")))
        } else if codex {
            format!("Codex CLI (experimental) em {}. Clique para verificar de novo.", config.address())
        } else if api {
            format!("{name} em {} (cobrança por token). Clique para testar a chave.", config.address())
        } else if self.service_online == Some(false) {
            "Claude Code CLI (`claude`) não encontrado. Instale-o e entre na sua conta; clique para procurar de novo.".to_string()
        } else {
            let version = self.service_version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
            format!(
                "Claude Code CLI{version} em {}. Clique para verificar a instalação de novo.",
                config.address()
            )
        };
        status_item("claude-status", false)
            .tooltip(tooltip(tip))
            .child(if checking {
                spinner("claude-status-spin", px(11.), theme::ACCENT).into_any_element()
            } else {
                div().size(px(7.)).rounded_full().bg(color(dot)).into_any_element()
            })
            .child(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                if codex && this.codex_signed_out() {
                    this.sign_in_to_codex(cx);
                } else {
                    this.recheck_service(cx);
                }
            }))
    }

    /// Publication of this computer's ID and the network observations behind it.
    fn render_network_status(&self) -> impl IntoElement {
        use rcd_core::net::DhtState;
        let net = &self.net;
        let (dot, label) = match (net.dht, net.published) {
            _ if !net.refreshed => (theme::YELLOW, "Verificando rede…"),
            (DhtState::Ready, true) => (theme::GREEN, "ID publicado na DHT"),
            (DhtState::Ready, false) => (theme::YELLOW, "Publicação pendente"),
            (DhtState::Starting, _) => (theme::YELLOW, "Conectando à DHT…"),
            (DhtState::Off, _) => (theme::YELLOW, "DHT desativada"),
            (DhtState::Unreachable, _) => (theme::YELLOW, "DHT indisponível"),
        };
        let mut details = vec![net.nat.label().to_string()];
        if net.ipv6 {
            details.push("IPv6".into());
        }
        if let Some(m) = net.mapping {
            details.push(format!("porta mapeada via {}", m.protocol.label()));
        }
        let tip = format!(
            "{label}. Rede deste computador: {}.\nConexões são sempre diretas entre os dois computadores, sem servidor no meio.",
            details.join(", ")
        );
        div()
            .id("network-status")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(5.))
            .px(px(6.))
            .h(px(22.))
            .rounded(px(5.))
            .whitespace_nowrap()
            .hover(|s| s.bg(color(theme::HOVER)))
            .tooltip(tooltip(tip))
            .child(div().size(px(7.)).flex_none().rounded_full().bg(color(dot)))
            .child(label)
    }

    fn render_update_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let item = |text: String, c: u32| {
            status_item("update", false)
                .text_color(color(c))
                .child(icon(Icon::Refresh, color(c)).size(px(13.)))
                .child(text)
        };
        match &self.update {
            UpdateState::None => div().into_any_element(),
            UpdateState::Available(r) if r.reinstall => item(update_label("Reinstalar", &r.version), theme::ACCENT)
                .tooltip(tooltip(format!(
                    "Instala a versão {} com a assinatura da release para manter as permissões de tela no macOS.",
                    r.version
                )))
                .on_click(cx.listener(|this, _, _, cx| this.install_update(cx)))
                .into_any_element(),
            UpdateState::Available(r) => item(update_label("Atualizar", &r.version), theme::ACCENT)
                .tooltip(tooltip(format!("Baixar e instalar a versão {}", r.version)))
                .on_click(cx.listener(|this, _, _, cx| this.install_update(cx)))
                .into_any_element(),
            UpdateState::Installing(v) => div()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(spinner("update-spinner", px(13.), theme::MUTED))
                .child(div().max_w(px(180.)).ellipsis().child(format!("Baixando v{v}…")))
                .into_any_element(),
            UpdateState::Ready(v) => item(update_label("Reiniciar", v), theme::GREEN)
                .tooltip(tooltip(format!("Reiniciar para usar a versão {v}")))
                .on_click(cx.listener(|this, _, _, cx| this.restart_for_update(cx)))
                .into_any_element(),
            UpdateState::Failed(e) => div()
                .max_w(px(300.))
                .ellipsis()
                .text_color(color(theme::RED))
                .child(format!("Falha na atualização: {e}"))
                .into_any_element(),
        }
    }
}

fn usage_label(input: u64, output: u64) -> String {
    format!("{} ent. · {} saí.", crate::thread::tokens(input), crate::thread::tokens(output))
}

fn update_label(action: &str, version: &str) -> String {
    if version.len() <= 12 && version.bytes().all(|b| b.is_ascii_graphic()) {
        format!("{action} v{version}")
    } else {
        action.to_string()
    }
}

/// A labeled on/off button for a pane: lit while the pane shows.
fn pane_toggle(id: &'static str, glyph: Icon, label: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
    let fg = if on { theme::TEXT_BRIGHT } else { theme::MUTED };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(5.))
        .h(px(24.))
        .px(px(8.))
        .rounded(px(5.))
        .whitespace_nowrap()
        .cursor_pointer()
        .text_color(color(fg))
        .when(on, |d| d.bg(color(theme::HOVER)).border_1().border_color(color(theme::ACCENT)))
        .hover(|s| s.bg(color(theme::HOVER_STRONG)))
        .active(|s| s.bg(color(theme::SELECTED)))
        .child(icon(glyph, color(fg)).size(px(13.)))
        .child(label)
}

/// Minimize, maximize (or restore) and close, drawn with the system's own icon font.
fn windows_caption_buttons(window: &Window) -> impl IntoElement {
    let button = |id: &'static str, glyph: &'static str, area: WindowControlArea, close: bool| {
        let (hover_bg, pressed_bg, hover_fg) = if close {
            (0xc42b1c, 0xa52218, 0xffffff)
        } else {
            (theme::HOVER_STRONG, theme::SELECTED, theme::TEXT_BRIGHT)
        };
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .w(px(46.))
            .h_full()
            .occlude()
            .text_color(color(theme::TEXT))
            .hover(move |s| s.bg(color(hover_bg)).text_color(color(hover_fg)))
            .active(move |s| s.bg(color(pressed_bg)).text_color(color(hover_fg)))
            .window_control_area(area)
            .child(glyph)
    };
    div()
        .flex()
        .flex_none()
        .h_full()
        .font_family(theme::caption_font())
        .text_size(px(10.))
        .child(button("minimize", "\u{e921}", WindowControlArea::Min, false))
        .child(if window.is_maximized() {
            button("restore", "\u{e923}", WindowControlArea::Max, false)
        } else {
            button("maximize", "\u{e922}", WindowControlArea::Max, false)
        })
        .child(button("close", "\u{e8bb}", WindowControlArea::Close, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_keep_actions_short_and_usage_in_portuguese() {
        assert_eq!(usage_label(1000, 2), "1,0 mil ent. · 2 saí.");
        assert_eq!(update_label("Atualizar", "0.1.22"), "Atualizar v0.1.22");
        for action in ["Atualizar", "Reinstalar", "Reiniciar"] {
            assert_eq!(update_label(action, &"9".repeat(200)), action);
            assert_eq!(update_label(action, "1\n2"), action);
        }
    }
}

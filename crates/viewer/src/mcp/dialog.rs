use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, TestSupportExt as _,
    WeakEntity, Window, div, prelude::FluentBuilder as _, px,
};
use serde_json::json;

use super::bridge::McpAccessMode;
use crate::app::AppView;
use crate::theme::TABULAR_FIGURES;

struct McpDialogView {
    app: WeakEntity<AppView>,
    copied: bool,
    _sub: Option<Subscription>,
}

impl McpDialogView {
    fn new(app: WeakEntity<AppView>, cx: &mut Context<Self>) -> Self {
        let sub = app
            .upgrade()
            .map(|entity| cx.observe(&entity, |_, _, cx| cx.notify()));
        Self {
            app,
            copied: false,
            _sub: sub,
        }
    }

    fn set_mode(&mut self, mode: McpAccessMode, window: &mut Window, cx: &mut Context<Self>) {
        let _alive = self
            .app
            .update(cx, |app, cx| app.set_mcp_mode(mode, window, cx));
        cx.notify();
    }

    fn copy_client_config(&mut self, cx: &mut Context<Self>) {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.to_str().map(str::to_owned))
            .unwrap_or_else(|| "strikebrain-viewer".to_owned());
        let config = json!({
            "mcpServers": {
                "strikebrain-viewer": {
                    "command": exe,
                    "args": ["mcp"],
                }
            }
        });
        let text = serde_json::to_string_pretty(&config).unwrap_or_default();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = true;
        cx.notify();
    }
}

impl Render for McpDialogView {
    #[expect(
        clippy::too_many_lines,
        reason = "renders mode picker, connection status, config copy action, and live audit log"
    )]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (mode, port, last_error, entries) = self
            .app
            .read_with(cx, |app, _| {
                let host = app.mcp_host();
                (
                    host.mode(),
                    host.port(),
                    host.last_error().map(str::to_owned),
                    host.audit_entries()
                        .iter()
                        .rev()
                        .take(30)
                        .cloned()
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or((McpAccessMode::Off, None, None, Vec::new()));

        let theme = cx.theme().clone();
        let modes = [
            (McpAccessMode::Off, "mcp-mode-off", "Off"),
            (McpAccessMode::ReadOnly, "mcp-mode-read-only", "Read-Only"),
            (McpAccessMode::UiControl, "mcp-mode-ui", "UI Control"),
            (McpAccessMode::Full, "mcp-mode-full", "UI + Organize"),
        ];

        let status_text: SharedString = match (mode, port, last_error.as_deref()) {
            (_, _, Some(err)) => format!("Error: {err}").into(),
            (McpAccessMode::Off, _, None) => "Stopped".into(),
            (_, Some(p), None) => {
                format!("Listening on 127.0.0.1:{p} · Bearer token (0600)").into()
            }
            (_, None, None) => "Starting…".into(),
        };

        v_flex()
            .id("mcp-dialog")
            .test_support()
            .w_full()
            .gap_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Access Policy"),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .children(modes.into_iter().map(|(m, id, label)| {
                                let active = mode == m;
                                let btn = Button::new(id).small().label(label);
                                let btn = if active { btn.primary() } else { btn.outline() };
                                btn.on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_mode(m, window, cx);
                                }))
                            })),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.35))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .child(
                                Icon::new(if port.is_some() {
                                    Icons::Radio
                                } else {
                                    Icons::Lock
                                })
                                .size_3p5()
                                .text_color(if port.is_some() {
                                    theme.primary
                                } else {
                                    theme.muted_foreground
                                }),
                            )
                            .child(
                                div()
                                    .id("mcp-status-line")
                                    .test_support()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .font_features((*TABULAR_FIGURES).clone())
                                    .text_color(if last_error.is_some() {
                                        theme.danger
                                    } else {
                                        theme.foreground
                                    })
                                    .child(status_text),
                            ),
                    )
                    .child(
                        Button::new("mcp-copy-config")
                            .small()
                            .outline()
                            .icon(if self.copied {
                                Icons::Check
                            } else {
                                Icons::Copy
                            })
                            .label(if self.copied {
                                "Copied"
                            } else {
                                "Copy Client Config"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_client_config(cx);
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child("Recent Activity"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_features((*TABULAR_FIGURES).clone())
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{}", entries.len())),
                            ),
                    )
                    .child(
                        div()
                            .id("mcp-audit-log")
                            .test_support()
                            .w_full()
                            .max_h(px(210.))
                            .min_h(px(72.))
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .overflow_y_scrollbar()
                            .when(entries.is_empty(), |box_el| {
                                box_el.child(
                                    div()
                                        .px_3()
                                        .py_4()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child("No requests yet"),
                                )
                            })
                            .when(!entries.is_empty(), |box_el| {
                                box_el.child(v_flex().w_full().children(entries.into_iter().map(
                                    |entry| {
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .px_2p5()
                                            .py_1p5()
                                            .border_b_1()
                                            .border_color(theme.border.opacity(0.45))
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .size(px(6.))
                                                            .rounded_full()
                                                            .flex_shrink_0()
                                                            .bg(if entry.ok {
                                                                theme.primary
                                                            } else {
                                                                theme.danger
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(theme.foreground)
                                                            .truncate()
                                                            .child(entry.target),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.muted_foreground)
                                                    .truncate()
                                                    .max_w(px(220.))
                                                    .child(entry.detail),
                                            )
                                    },
                                )))
                            }),
                    ),
            )
    }
}

pub(crate) fn open(app: WeakEntity<AppView>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let body = cx.new(|cx| McpDialogView::new(app, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let body = body.clone();
        dialog
            .title("MCP Server")
            .w(px(560.))
            .entrance(DialogEntrance::None)
            .child(body)
            .footer(
                DialogFooter::new().w_full().justify_end().child(
                    Button::new("mcp-dialog-close")
                        .small()
                        .primary()
                        .label("Done")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    });
}

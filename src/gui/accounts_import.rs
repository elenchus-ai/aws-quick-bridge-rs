use super::account_import_input::AccountImportInput;
use super::components::{BtnVariant, Theme};
use super::{BridgeApp, MONO_FONT, SignInState};
use crate::account_import::{AccountImporter, ImportPreview, ImportReport, PreparedImport};
use anyhow::Result;
use gpui::{Context, Div, Focusable, PathPromptOptions, Window, div, prelude::*, px};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

#[derive(Clone, Default)]
pub(super) enum AccountImportState {
    #[default]
    Closed,
    Input,
    Reading,
    Preview {
        items: Arc<ImportPreview>,
        overwrite: bool,
    },
    Importing,
    SaveFailed {
        items: Arc<PreparedImport>,
        overwrite: bool,
    },
    Finished(Arc<ImportReport>),
}

impl AccountImportState {
    pub(super) fn is_open(&self) -> bool {
        !matches!(self, Self::Closed)
    }

    pub(super) fn is_busy(&self) -> bool {
        matches!(self, Self::Reading | Self::Importing)
    }
}

impl BridgeApp {
    pub(super) fn open_account_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut st = self.shared.lock();
        if !matches!(st.sign_in, SignInState::Idle) || st.account_import.is_open() {
            return;
        }
        st.account_import = AccountImportState::Input;
        drop(st);

        let input = cx.new(AccountImportInput::new);
        cx.observe(&input, |_, _, cx| cx.notify()).detach();
        input.focus_handle(cx).focus(window);
        self.account_import_input = Some(input);
        self.bump_ui();
    }

    fn close_account_import(&mut self, window: &mut Window) {
        let mut st = self.shared.lock();
        if !st.account_import.is_busy() {
            st.account_import = AccountImportState::Closed;
            drop(st);
            self.account_import_input = None;
            self.focus.focus(window);
            self.bump_ui();
        }
    }

    fn start_account_import_read(&self) -> Option<AccountImportState> {
        let mut st = self.shared.lock();
        if !matches!(st.sign_in, SignInState::Idle)
            || !matches!(
                st.account_import,
                AccountImportState::Input
                    | AccountImportState::Preview { .. }
                    | AccountImportState::Finished(_)
            )
        {
            return None;
        }
        let previous = std::mem::replace(&mut st.account_import, AccountImportState::Reading);
        self.bump_ui();
        Some(previous)
    }

    fn preview_account_import(
        &self,
        read: impl FnOnce() -> Result<ImportPreview> + Send + 'static,
    ) {
        let shared = self.shared.clone();
        let rev = self.ui_rev.clone();
        self.rt.spawn_blocking(move || {
            let result = read();
            let mut st = shared.lock();
            st.account_import = match result {
                Ok(items) => AccountImportState::Preview {
                    items: Arc::new(items),
                    overwrite: false,
                },
                Err(error) => {
                    st.toasts.push(
                        "读取账号数据失败".into(),
                        Some(error.to_string()),
                        true,
                        Instant::now(),
                    );
                    AccountImportState::Input
                }
            };
            rev.fetch_add(1, Ordering::Release);
        });
    }

    fn paste_account_import(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = &self.account_import_input else {
            return;
        };
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            self.set_toast(
                "剪贴板没有文本",
                Some("请先复制要导入的 JSON 文本".into()),
                true,
            );
            return;
        };
        if input.update(cx, |input, cx| input.replace_all(text, cx)) {
            input.focus_handle(cx).focus(window);
        } else {
            self.set_toast("账号数据超过 4 MiB", None, true);
        }
    }

    fn edit_account_import_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        let mut st = self.shared.lock();
        if !matches!(
            st.account_import,
            AccountImportState::Preview { .. } | AccountImportState::Finished(_)
        ) {
            return;
        }
        st.account_import = AccountImportState::Input;
        drop(st);
        if let Some(input) = &self.account_import_input {
            input.focus_handle(cx).focus(window);
        }
        self.bump_ui();
    }

    fn preview_account_import_input(&self, cx: &Context<Self>) {
        let Some(text) = self
            .account_import_input
            .as_ref()
            .map(|input| input.read(cx).text())
            .filter(|text| !text.trim().is_empty())
        else {
            return;
        };
        if self.start_account_import_read().is_some() {
            let text = text.to_owned();
            self.preview_account_import(move || AccountImporter::preview(&text));
        }
    }

    fn choose_account_import_file(&mut self, cx: &mut Context<Self>) {
        let Some(previous) = self.start_account_import_read() else {
            return;
        };
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择账号文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let selection = selection.await;
            let _ = this.update(cx, |view, _| {
                match selection {
                    Ok(Ok(paths)) => {
                        if let Some(path) = paths.into_iter().flatten().next() {
                            view.preview_account_import(move || {
                                AccountImporter::preview_file(&path)
                            });
                            return;
                        }
                    }
                    _ => view.set_toast("无法打开账号文件选择窗口", None, true),
                }
                view.shared.lock().account_import = previous;
                view.bump_ui();
            });
        })
        .detach();
    }

    fn set_account_import_overwrite(&self, value: bool) {
        let mut st = self.shared.lock();
        if let AccountImportState::Preview { overwrite, .. } = &mut st.account_import {
            *overwrite = value;
            self.bump_ui();
        }
    }

    fn confirm_account_import(&self, cx: &mut Context<Self>) {
        let input = {
            let mut st = self.shared.lock();
            if !matches!(st.sign_in, SignInState::Idle) {
                return;
            }
            let input = match &st.account_import {
                AccountImportState::Preview { items, .. } if items.ready > 0 => {
                    st.account_import.clone()
                }
                AccountImportState::SaveFailed { .. } => st.account_import.clone(),
                _ => return,
            };
            st.account_import = AccountImportState::Importing;
            input
        };
        if let Some(input) = &self.account_import_input {
            input.update(cx, |input, cx| input.replace_all(String::new(), cx));
        }
        self.bump_ui();

        let pool = self.pool.clone();
        let shared = self.shared.clone();
        let rev = self.ui_rev.clone();
        self.rt.spawn(async move {
            let (items, overwrite) = match input {
                AccountImportState::Preview { items, overwrite } => (
                    Arc::new(
                        AccountImporter::new(&pool)
                            .prepare(Arc::unwrap_or_clone(items), overwrite)
                            .await,
                    ),
                    overwrite,
                ),
                AccountImportState::SaveFailed { items, overwrite } => (items, overwrite),
                _ => unreachable!("the import has already been validated"),
            };
            let to_save = Arc::clone(&items);
            let result = tokio::task::spawn_blocking(move || {
                AccountImporter::new(&pool).commit(&to_save, overwrite)
            })
            .await;
            let mut st = shared.lock();
            st.account_import = match result {
                Ok(Ok(report)) => AccountImportState::Finished(Arc::new(report)),
                _ => {
                    st.toasts
                        .push("保存账号失败".into(), None, true, Instant::now());
                    AccountImportState::SaveFailed { items, overwrite }
                }
            };
            rev.fetch_add(1, Ordering::Release);
        });
    }

    fn import_failures(theme: Theme, failed: &[(String, String)]) -> Div {
        div().when(!failed.is_empty(), |el| {
            el.child(
                Self::card_well(theme)
                    .id("account-import-failures")
                    .max_h(px(160.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .text_size(px(12.0))
                    .text_color(theme.text_secondary)
                    .children(
                        failed
                            .iter()
                            .map(|(label, reason)| div().child(format!("{label} · {reason}"))),
                    ),
            )
        })
    }

    pub(super) fn render_account_import(
        &self,
        theme: Theme,
        state: &AccountImportState,
        cx: &mut Context<Self>,
    ) -> Div {
        let busy = state.is_busy();
        let editing = matches!(state, AccountImportState::Input);
        let input = self.account_import_input.as_ref();
        let has_text = input.is_some_and(|input| !input.read(cx).text().trim().is_empty());
        let card = Self::card(theme).flex().flex_col().gap(px(10.0)).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(Self::section_header(theme, "导入账号"))
                .when(!busy, |el| {
                    el.child(
                        div()
                            .id("account-import-close-tip")
                            .tooltip(Self::text_tooltip(theme, "关闭导入面板"))
                            .child(Self::button_with_content(
                                theme,
                                "account-import-close",
                                false,
                                false,
                                BtnVariant::Ghost,
                                |_| {
                                    [div()
                                        .text_size(px(22.0))
                                        .line_height(px(24.0))
                                        .child("×")
                                        .into_any_element()]
                                },
                                |this, window, _| this.close_account_import(window),
                                cx,
                            )),
                    )
                }),
        );
        let source_controls = matches!(
            state,
            AccountImportState::Input
                | AccountImportState::Preview { .. }
                | AccountImportState::Finished(_)
        )
        .then(|| {
            let source_buttons = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(8.0))
                .child(Self::button(
                    theme,
                    "account-import-file",
                    Some("icons/document-text-bold.svg"),
                    false,
                    "选择文件",
                    BtnVariant::Secondary,
                    |this, _, cx| this.choose_account_import_file(cx),
                    cx,
                ))
                .child(if editing {
                    Self::button(
                        theme,
                        "account-import-paste",
                        Some("icons/copy-bold.svg"),
                        false,
                        "粘贴 JSON",
                        BtnVariant::Ghost,
                        |this, window, cx| this.paste_account_import(window, cx),
                        cx,
                    )
                } else {
                    Self::button(
                        theme,
                        "account-import-edit",
                        None,
                        false,
                        "编辑 JSON",
                        BtnVariant::Ghost,
                        |this, window, cx| this.edit_account_import_input(window, cx),
                        cx,
                    )
                });
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(source_buttons)
                .when(editing, |el| {
                    el.child(Self::button(
                        theme,
                        "account-import-preview",
                        None,
                        false,
                        "预览导入",
                        if has_text {
                            BtnVariant::Primary
                        } else {
                            BtnVariant::Disabled
                        },
                        |this, _, cx| this.preview_account_import_input(cx),
                        cx,
                    ))
                })
        });
        let status = |label| {
            div()
                .text_size(px(12.0))
                .text_color(theme.text_secondary)
                .child(label)
        };
        match state {
            AccountImportState::Closed => card,
            AccountImportState::Input => card
                .child(status(
                    "支持 Quick Bridge、Magpie 和手工凭据的 JSON 或 JSONL。",
                ))
                .when_some(input, |panel, input| {
                    panel.child(
                        Self::card_well(theme)
                            .h(px(180.0))
                            .min_w_0()
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .font_family(MONO_FONT)
                            .child(input.clone()),
                    )
                })
                .children(source_controls),
            AccountImportState::Reading => card.child(status("正在读取账号")),
            AccountImportState::Importing => card.child(status("正在验证并保存账号")),
            AccountImportState::Preview { items, overwrite } => card
                .children(source_controls)
                .child(format!(
                    "待验证 {} 项，格式或配置错误 {} 项",
                    items.ready,
                    items.failed.len()
                ))
                .child(Self::import_failures(theme, &items.failed))
                .when(items.ready > 0, |el| {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(8.0))
                            .child(status("重复账号"))
                            .children([false, true].map(|value| {
                                Self::button(
                                    theme,
                                    if value {
                                        "import-overwrite"
                                    } else {
                                        "import-skip"
                                    },
                                    None,
                                    false,
                                    if value { "覆盖" } else { "跳过" },
                                    if value == *overwrite {
                                        BtnVariant::Secondary
                                    } else {
                                        BtnVariant::Ghost
                                    },
                                    move |this, _, _| this.set_account_import_overwrite(value),
                                    cx,
                                )
                            }))
                            .child(Self::button(
                                theme,
                                "account-import-confirm",
                                None,
                                false,
                                "确认导入",
                                BtnVariant::Primary,
                                |this, _, cx| this.confirm_account_import(cx),
                                cx,
                            )),
                    )
                }),
            AccountImportState::SaveFailed { .. } => card
                .child(status("账号文件保存失败。可以重试保存已验证的会话。"))
                .child(div().child(Self::button(
                    theme,
                    "account-import-retry",
                    None,
                    false,
                    "重试保存",
                    BtnVariant::Primary,
                    |this, _, cx| this.confirm_account_import(cx),
                    cx,
                ))),
            AccountImportState::Finished(report) => card
                .children(source_controls)
                .child(format!(
                    "新增 {} · 更新 {} · 跳过 {} · 失败 {}",
                    report.added,
                    report.updated,
                    report.skipped,
                    report.failed.len()
                ))
                .child(Self::import_failures(theme, &report.failed)),
        }
    }
}

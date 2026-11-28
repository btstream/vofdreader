//! Print settings and submission for the document captured at Ctrl+P.

use crate::printing::cups::{self, Paper, Printers};
use crate::*;

pub(crate) struct PrintDialog {
    doc: Arc<OfdDocument>,
    renderer: Arc<PageRenderer>,
    file_name: String,
    current_page: usize,
    printers: Printers,
    printer: Option<String>,
    ranges: Entity<InputState>,
    copies: Entity<InputState>,
    paper: Paper,
    discovery_error: Option<String>,
    error: Option<String>,
}

impl ReaderApp {
    pub(crate) fn on_print(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.start_print(window, cx);
    }

    /// One source of truth for the toolbar button and the Ctrl+P guard.
    pub(crate) fn print_ui_state(&self) -> printing::PrintUiState {
        printing::PrintUiState::new(
            self.active.doc.is_some(),
            self.active.renderer.is_some(),
            self.printing,
        )
    }

    pub(crate) fn start_print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.print_ui_state();
        if !state.enabled {
            // A running job stays silent; the button already shows it is busy.
            if !self.printing
                && let Some(reason) = state.reason
            {
                self.set_notice(reason, true, cx);
                cx.notify();
            }
            return;
        }
        let Some(doc) = self.active.doc.clone() else {
            return;
        };
        let Some(renderer) = self.active.renderer.clone() else {
            return;
        };

        let mut dialog = PrintDialog {
            doc,
            renderer,
            file_name: self.active.file_name.clone(),
            current_page: self.page,
            printers: Printers::default(),
            printer: None,
            ranges: cx
                .new(|cx| InputState::new(window, cx).placeholder("留空打印全部，例如 1,3-5")),
            copies: cx.new(|cx| InputState::new(window, cx).default_value("1")),
            paper: Paper::default(),
            discovery_error: None,
            error: None,
        };
        self.printing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            match cx.background_spawn(async { Printers::discover() }).await {
                Ok(printers) => {
                    dialog.printer = printers.default.clone();
                    dialog.printers = printers;
                }
                Err(error) => dialog.discovery_error = Some(error),
            }
            let _ = this.update(cx, |this, cx| {
                this.print_dialog = Some(dialog);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn cancel_print_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.print_dialog = None;
        self.printing = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn submit_cups_print(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.print_dialog else {
            return;
        };
        let Some(printer) = dialog.printer.clone() else {
            return;
        };
        let pages =
            match cups::selected_pages(&dialog.ranges.read(cx).value(), dialog.doc.page_count()) {
                Ok(pages) => pages,
                Err(error) => {
                    dialog.error = Some(error);
                    cx.notify();
                    return;
                }
            };
        let copies = dialog.copies.read(cx).value().trim().parse::<u16>();
        let Ok(copies @ 1..=999) = copies else {
            dialog.error = Some("份数必须在 1–999 之间".to_string());
            cx.notify();
            return;
        };
        let dialog = self.print_dialog.take().expect("print settings are open");
        self.focus_handle.focus(window, cx);
        cx.notify();
        let PrintDialog {
            doc,
            renderer,
            file_name,
            paper,
            ..
        } = dialog;
        cx.spawn(async move |this, cx| {
            let title = file_name.clone();
            let result = cx
                .background_spawn(async move {
                    let pdf = renderer
                        .render_print_pdf_pages(&doc, &pages)
                        .map_err(|error| format!("无法生成打印 PDF：{error}"))?;
                    cups::submit(&printer, &title, copies, paper, &pdf)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let (message, error) = match result {
                    Ok(()) => ("打印任务已提交".to_string(), false),
                    Err(error) => (format!("打印提交失败：{error}"), true),
                };
                this.finish_print(&file_name, message, error, cx);
            });
        })
        .detach();
    }

    fn open_system_print(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.print_dialog.take() else {
            return;
        };
        let PrintDialog {
            doc,
            renderer,
            file_name,
            current_page,
            ..
        } = dialog;
        let title = format!("打印 {file_name}");
        let page_count = doc.page_count();
        let parent = printing::parent_window_identifier(window);
        self.focus_handle.focus(window, cx);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let portal = printing::SystemPortal::connect().await?;
                    printing::run(
                        &portal,
                        parent.as_ref(),
                        &title,
                        page_count,
                        current_page,
                        |pages| {
                            renderer
                                .render_print_pdf_pages(&doc, pages)
                                .map_err(|error| error.to_string())
                        },
                    )
                    .await
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let (message, error) = match result {
                    Ok(()) => ("打印任务已提交".to_string(), false),
                    Err(failure) => (failure.user_message(), failure.is_error()),
                };
                this.finish_print(&file_name, message, error, cx);
            });
        })
        .detach();
    }

    fn finish_print(&mut self, name: &str, message: String, error: bool, cx: &mut Context<Self>) {
        self.printing = false;
        let message = if name.is_empty() || name == self.active.file_name {
            message
        } else {
            format!("{name}：{message}")
        };
        self.set_notice(message, error, cx);
        cx.notify();
    }

    pub(crate) fn print_settings_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        use gpui_kit::base::Disableable;

        let Some(dialog) = &self.print_dialog else {
            return div().into_any_element();
        };
        let p = self.palette();
        let default = dialog.printers.default.clone();
        let queues = dialog.printers.queues.clone();
        let printer_entity = cx.entity().downgrade();
        let paper_entity = printer_entity.clone();
        let selected = dialog.printer.as_deref().map(|printer| {
            if Some(printer) == default.as_deref() {
                format!("{printer}（系统默认）")
            } else {
                printer.to_string()
            }
        });
        let printer_label = selected.unwrap_or_else(|| "选择打印机".to_string());
        let has_queues = !queues.is_empty();
        let printer = Button::new("print-printer")
            .label(printer_label)
            .disabled(!has_queues)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                for queue in &queues {
                    let entity = printer_entity.clone();
                    let label = if Some(queue) == default.as_ref() {
                        format!("{queue}（系统默认）")
                    } else {
                        queue.clone()
                    };
                    let queue = queue.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            if let Some(dialog) = &mut this.print_dialog {
                                dialog.printer = Some(queue.clone());
                                cx.notify();
                            }
                        });
                    }));
                }
                menu
            });
        let paper = Button::new("print-paper")
            .label(dialog.paper.label())
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |mut menu, _, _| {
                for paper in Paper::CHOICES {
                    let entity = paper_entity.clone();
                    menu =
                        menu.item(PopupMenuItem::new(paper.label()).on_click(move |_, _, cx| {
                            let _ = entity.update(cx, |this, cx| {
                                if let Some(dialog) = &mut this.print_dialog {
                                    dialog.paper = paper;
                                    cx.notify();
                                }
                            });
                        }));
                }
                menu
            });
        let hint = match (
            &dialog.discovery_error,
            has_queues,
            dialog.printers.default.is_some(),
        ) {
            (Some(error), _, _) => Some(format!("无法查询打印机：{error}")),
            (None, false, _) => Some("未找到可用的打印机。".to_string()),
            (None, true, false) => Some("系统未设置默认打印机，请选择要使用的打印机。".to_string()),
            _ => None,
        };
        div()
            .id("print-settings-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .justify_center()
            .items_center()
            .bg(rgba(0x0E111680))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("print-settings")
                    .w(px(460.0))
                    .max_w_full()
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(p.border))
                    .bg(rgb(p.surface))
                    .text_color(rgb(p.text))
                    .shadow_lg()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("打印设置"))
                    .child(div().text_color(rgb(p.text_secondary)).child(format!(
                        "{} · {} 页",
                        dialog.file_name,
                        dialog.doc.page_count()
                    )))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child("打印机")
                            .child(printer),
                    )
                    .children(hint.map(|hint| div().text_color(rgb(p.text_secondary)).child(hint)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child("页码")
                            .child(div().flex_1().child(Input::new(&dialog.ranges))),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child("份数")
                            .child(div().w(px(68.0)).child(Input::new(&dialog.copies)))
                            .child("纸张")
                            .child(paper),
                    )
                    .children(dialog.error.clone().map(|error| div().child(error)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("print-system")
                                    .ghost()
                                    .label("系统对话框…")
                                    .tooltip("在系统对话框中另行配置，或打印到 PDF")
                                    .on_click(cx.listener(Self::open_system_print)),
                            )
                            .child(
                                Button::new("print-cancel")
                                    .label("取消")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.cancel_print_settings(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("print-confirm")
                                    .primary()
                                    .label("打印")
                                    .disabled(dialog.printer.is_none())
                                    .on_click(cx.listener(Self::submit_cups_print)),
                            ),
                    ),
            )
            .into_any_element()
    }
}

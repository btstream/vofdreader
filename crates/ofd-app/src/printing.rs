//! Print entry point shared by the toolbar and Ctrl+P.
//!
//! The portal implementation is Linux-only. Keeping this module out of other
//! targets is what leaves them with no print entry that could look usable but
//! do nothing.

pub(crate) mod cups;
pub(crate) mod portal;
mod selection;
mod wire;

#[cfg(test)]
mod wire_tests;
#[cfg(test)]
mod workflow_tests;

pub(crate) use portal::{SystemPortal, parent_window_identifier, run};
pub(crate) use selection::PreparedPrint;

/// Why a print attempt did not reach the printer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrintFailure {
    /// The user dismissed the system dialog; nothing was submitted.
    Cancelled,
    /// No XDG Desktop Portal print backend is installed/available.
    PortalUnavailable,
    /// The system dialog could not be presented.
    Dialog(String),
    /// The portal response did not match the expected wire shape.
    Protocol(String),
    /// The returned page selection cannot be honored safely.
    Selection(String),
    /// The multi-page PDF could not be generated.
    Render(String),
    /// The temporary PDF file could not be prepared.
    Storage(String),
    /// The portal rejected the completed print request.
    Submit(String),
}

impl PrintFailure {
    /// A message for the existing status-bar notice.
    pub(crate) fn user_message(&self) -> String {
        match self {
            Self::Cancelled => "已取消打印".to_string(),
            Self::PortalUnavailable => {
                "系统打印服务不可用（未找到 XDG Desktop Portal 打印后端）".to_string()
            }
            Self::Dialog(error) => format!("无法打开系统打印对话框：{error}"),
            Self::Protocol(error) => format!("无法解析打印服务返回的数据：{error}"),
            Self::Selection(error) => format!("无法按所选设置打印：{error}"),
            Self::Render(error) => format!("无法生成打印 PDF：{error}"),
            Self::Storage(error) => format!("无法准备打印文件：{error}"),
            Self::Submit(error) => format!("打印提交失败：{error}"),
        }
    }

    /// Cancellations use the normal notice style, real failures the error one.
    pub(crate) fn is_error(&self) -> bool {
        !matches!(self, Self::Cancelled)
    }
}

/// Enabled state and disabled reason for the toolbar button and Ctrl+P.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PrintUiState {
    pub(crate) enabled: bool,
    pub(crate) reason: Option<&'static str>,
}

impl PrintUiState {
    pub(crate) fn new(has_document: bool, has_renderer: bool, printing: bool) -> Self {
        let reason = if printing {
            Some("正在打印，请稍候")
        } else if !has_document {
            Some("请先打开 OFD 文档")
        } else if !has_renderer {
            Some("文档渲染器尚未就绪")
        } else {
            None
        };
        Self {
            enabled: reason.is_none(),
            reason,
        }
    }
}

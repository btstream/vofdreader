//! Print through the XDG Desktop Portal.
//!
//! The system dialog returns printer settings and a one-shot token. The
//! application formats exactly the selected pages from `print-pages` /
//! `page-ranges` and submits that PDF with the token. The portal backends do
//! not re-apply ranges to a pre-rendered source file (GTK file backend copies
//! the stream; GTK/CUPS sends it without `GtkPrintJob` ranges; KDE ignores
//! `pages()`), so the application selection is the only one.
//!
//! A temporary file is created only after the user confirms the dialog. It is
//! kept open (and its offset rewound to zero) until the `Print` request has
//! returned, so the portal can read the descriptor; `NamedTempFile` then
//! removes it. A cancellation never creates the file or calls `Print`.

use std::future::Future;
use std::io::{Seek, SeekFrom, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ashpd::desktop::ResponseError;
use ashpd::desktop::print::PrintProxy;
use ashpd::zbus::proxy::SignalStream;
use ashpd::zbus::{self, Connection};
use ashpd::zvariant::{Fd, OwnedObjectPath};
use ashpd::{Error as AshpdError, PortalError, WindowIdentifier};
use futures_util::StreamExt;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tempfile::NamedTempFile;

use super::PreparedPrint;
use super::PrintFailure;
use super::wire::{self, OwnedWireDict, WireDict};
use crate::*;

const PORTAL_DESTINATION: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";

/// The one-shot token and settings returned by the portal dialog.
#[derive(Debug, Clone)]
pub(crate) struct PrintTicket {
    pub(crate) token: u32,
    pub(crate) prepared: PreparedPrint,
}

impl PrintTicket {
    pub(crate) fn token(&self) -> u32 {
        self.token
    }
}

pub(crate) type PortalFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, PrintFailure>> + Send + 'a>>;

/// The blocking parts of printing, isolated so the workflow can be tested
/// without a session bus or a real printer.
pub(crate) trait PrintPortal {
    fn prepare_print<'a>(
        &'a self,
        parent: Option<&'a WindowIdentifier>,
        title: &'a str,
    ) -> PortalFuture<'a, PrintTicket>;

    fn submit_print<'a>(
        &'a self,
        parent: Option<&'a WindowIdentifier>,
        title: &'a str,
        ticket: &'a PrintTicket,
        pdf: &'a NamedTempFile,
    ) -> PortalFuture<'a, ()>;
}

/// Holds one D-Bus sender for both halves of the print job.
pub(crate) struct SystemPortal {
    connection: Connection,
    version: u32,
}

impl SystemPortal {
    pub(crate) async fn connect() -> Result<Self, PrintFailure> {
        let connection = Connection::session()
            .await
            .map_err(|error| classify(AshpdError::Zbus(error), Stage::Dialog))?;
        // Only read the version through the typed proxy. Print settings use
        // raw dictionaries to accommodate differences between backends.
        let proxy = PrintProxy::with_connection(connection.clone())
            .await
            .map_err(|error| classify(error, Stage::Dialog))?;
        Ok(Self {
            connection,
            version: proxy.version(),
        })
    }
}

impl PrintPortal for SystemPortal {
    fn prepare_print<'a>(
        &'a self,
        parent: Option<&'a WindowIdentifier>,
        title: &'a str,
    ) -> PortalFuture<'a, PrintTicket> {
        Box::pin(async move {
            let print_proxy = print_proxy(&self.connection, Stage::Dialog).await?;
            let (handle_token, request_proxy, mut response) =
                open_request(&self.connection, Stage::Dialog).await?;
            let expected_path = request_proxy.path().to_string();

            let parent = parent.map(ToString::to_string).unwrap_or_default();
            let body = (
                parent,
                title.to_string(),
                WireDict::new(),
                WireDict::new(),
                wire::prepare_options(self.version, &handle_token),
            );
            let handle: OwnedObjectPath = print_proxy
                .call("PreparePrint", &body)
                .await
                .map_err(|error| classify(AshpdError::Zbus(error), Stage::Dialog))?;
            ensure_handle(&handle, &expected_path, Stage::Dialog)?;

            let (status, results) = await_response(&mut response, Stage::Dialog).await?;
            ensure_success(status, Stage::Dialog)?;
            let (token, prepared) = wire::parse_prepare_results(results)?;
            Ok(PrintTicket { token, prepared })
        })
    }

    fn submit_print<'a>(
        &'a self,
        parent: Option<&'a WindowIdentifier>,
        title: &'a str,
        ticket: &'a PrintTicket,
        pdf: &'a NamedTempFile,
    ) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            let print_proxy = print_proxy(&self.connection, Stage::Submit).await?;
            let (handle_token, request_proxy, mut response) =
                open_request(&self.connection, Stage::Submit).await?;
            let expected_path = request_proxy.path().to_string();

            let parent = parent.map(ToString::to_string).unwrap_or_default();
            let body = (
                parent,
                title.to_string(),
                Fd::from(pdf.as_file()),
                wire::print_options(self.version, ticket.token(), &handle_token),
            );
            let handle: OwnedObjectPath = print_proxy
                .call("Print", &body)
                .await
                .map_err(|error| classify(AshpdError::Zbus(error), Stage::Submit))?;
            ensure_handle(&handle, &expected_path, Stage::Submit)?;

            let (status, _results) = await_response(&mut response, Stage::Submit).await?;
            ensure_success(status, Stage::Submit)
        })
    }
}

async fn print_proxy(
    connection: &Connection,
    stage: Stage,
) -> Result<zbus::Proxy<'static>, PrintFailure> {
    zbus::Proxy::new(
        connection,
        PORTAL_DESTINATION,
        PORTAL_PATH,
        wire::PORTAL_PRINT_INTERFACE,
    )
    .await
    .map_err(|error| classify(AshpdError::Zbus(error), stage))
}

/// Subscribes to the request path before the method call, as required by the
/// portal protocol. Creating the proxy first makes `ReceiveSignal` active
/// against the same connection before the portal can emit the response.
async fn open_request(
    connection: &Connection,
    stage: Stage,
) -> Result<(String, zbus::Proxy<'static>, SignalStream<'static>), PrintFailure> {
    let handle_token = new_handle_token();
    let request_path = request_path(connection, &handle_token, stage)?;
    let object_path = zbus::zvariant::ObjectPath::try_from(request_path.clone())
        .map_err(|_| stage_error(stage, "门户请求路径无效"))?
        .into_owned();
    let request_proxy = zbus::Proxy::new(
        connection,
        PORTAL_DESTINATION,
        object_path,
        REQUEST_INTERFACE,
    )
    .await
    .map_err(|error| classify(AshpdError::Zbus(error), stage))?;
    let response = request_proxy
        .receive_signal("Response")
        .await
        .map_err(|error| classify(AshpdError::Zbus(error), stage))?;
    Ok((handle_token, request_proxy, response))
}

fn new_handle_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("vofd_{}_{sequence}_{nanos}", std::process::id())
}

fn request_path(
    connection: &Connection,
    handle_token: &str,
    stage: Stage,
) -> Result<String, PrintFailure> {
    let unique_name = connection
        .unique_name()
        .ok_or_else(|| stage_error(stage, "D-Bus 连接没有唯一名称"))?;
    let sender = unique_name.trim_start_matches(':').replace('.', "_");
    Ok(format!(
        "/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"
    ))
}

fn ensure_handle(
    handle: &OwnedObjectPath,
    expected: &str,
    stage: Stage,
) -> Result<(), PrintFailure> {
    if handle.as_str() == expected {
        Ok(())
    } else {
        Err(stage_error(
            stage,
            format!(
                "门户返回的请求句柄不匹配：期望 {expected}，实际 {}",
                handle.as_str()
            ),
        ))
    }
}

async fn await_response(
    response: &mut SignalStream<'_>,
    stage: Stage,
) -> Result<(u32, OwnedWireDict), PrintFailure> {
    let message = response
        .next()
        .await
        .ok_or_else(|| classify(AshpdError::NoResponse, stage))?;
    message
        .body()
        .deserialize::<(u32, OwnedWireDict)>()
        .map_err(|error| classify(AshpdError::Zbus(error), stage))
}

fn ensure_success(status: u32, stage: Stage) -> Result<(), PrintFailure> {
    match status {
        0 => Ok(()),
        1 => Err(PrintFailure::Cancelled),
        2 => Err(stage_error(stage, "系统打印对话框未完成")),
        other => Err(stage_error(
            stage,
            format!("系统打印对话框返回了未知状态 {other}"),
        )),
    }
}

fn stage_error(stage: Stage, message: impl Into<String>) -> PrintFailure {
    let message = message.into();
    match stage {
        Stage::Dialog => PrintFailure::Dialog(message),
        Stage::Submit => PrintFailure::Submit(message),
    }
}

/// Runs the confirm-then-render-then-submit sequence.
///
/// The document is captured before the dialog opens. If the reader switches or
/// closes it while the dialog is shown, this job still prints that captured
/// document when the user confirms; the token, pages, PDF and temporary file
/// all belong to the same job. That keeps the busy flag meaningful and avoids a
/// half-cancelled portal request that cannot be closed through the high-level
/// portal API.
pub(crate) async fn run<P, R>(
    portal: &P,
    parent: Option<&WindowIdentifier>,
    title: &str,
    page_count: usize,
    current_page: usize,
    render_pdf: R,
) -> Result<(), PrintFailure>
where
    P: PrintPortal + ?Sized,
    R: FnOnce(&[usize]) -> Result<Vec<u8>, String>,
{
    // The system dialog selects printer, ranges, copies and paper. Confirm
    // first, so cancelling costs neither a PDF render nor a temp file.
    let ticket = portal.prepare_print(parent, title).await?;
    let pages = ticket.prepared.selected_pages(page_count, current_page)?;

    let pdf = render_pdf(&pages).map_err(PrintFailure::Render)?;
    if pdf.is_empty() {
        return Err(PrintFailure::Render("生成的 PDF 为空".to_string()));
    }

    let file = write_temp_pdf(&pdf)?;

    // The file and the token both live only until this call returns. The PDF
    // already contains the selected pages; the token only reaches the original
    // dialog-selected printer and its non-page settings (copies, paper, ...).
    portal.submit_print(parent, title, &ticket, &file).await
}

/// Creates the 0600 temporary PDF and leaves its descriptor at offset zero.
fn write_temp_pdf(pdf: &[u8]) -> Result<NamedTempFile, PrintFailure> {
    let mut file = tempfile::Builder::new()
        .prefix("vofdreader-print-")
        .suffix(".pdf")
        .tempfile()
        .map_err(|error| PrintFailure::Storage(error.to_string()))?;
    file.write_all(pdf)
        .map_err(|error| PrintFailure::Storage(error.to_string()))?;
    file.flush()
        .map_err(|error| PrintFailure::Storage(error.to_string()))?;
    // The portal receives the same open file description. Without rewinding,
    // a backend that reads from the descriptor would start at EOF.
    file.as_file_mut()
        .seek(SeekFrom::Start(0))
        .map_err(|error| PrintFailure::Storage(error.to_string()))?;
    Ok(file)
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Dialog,
    Submit,
}

pub(crate) fn classify(error: AshpdError, stage: Stage) -> PrintFailure {
    match error {
        AshpdError::Response(ResponseError::Cancelled) => PrintFailure::Cancelled,
        AshpdError::Portal(PortalError::Cancelled(_) | PortalError::WindowDestroyed(_)) => {
            PrintFailure::Cancelled
        }
        AshpdError::PortalNotFound(_) => PrintFailure::PortalUnavailable,
        // A session bus without the portal name (or without a usable bus at
        // all) means there is no backend to hand the job to. The D-Bus call is
        // not reached, so this is an availability problem, not a dialog error.
        AshpdError::Zbus(
            ashpd::zbus::Error::Connection(..)
            | ashpd::zbus::Error::Address(_)
            | ashpd::zbus::Error::InputOutput(_),
        ) => PrintFailure::PortalUnavailable,
        AshpdError::Zbus(ashpd::zbus::Error::FDO(error))
            if matches!(
                &*error,
                ashpd::zbus::fdo::Error::ServiceUnknown(_)
                    | ashpd::zbus::fdo::Error::NameHasNoOwner(_)
            ) =>
        {
            PrintFailure::PortalUnavailable
        }
        other => match stage {
            Stage::Dialog => PrintFailure::Dialog(other.to_string()),
            Stage::Submit => PrintFailure::Submit(other.to_string()),
        },
    }
}

/// Returns a stable parent identifier when the window is X11.
///
/// X11 needs only the already-existing XID and is safe to read synchronously.
/// Wayland would require exporting the `wl_surface` through xdg-foreign while
/// the window is alive; GPUI does not expose that handle, so we intentionally
/// leave the dialog unparented there instead of keeping a raw pointer across
/// the async portal request.
pub(crate) fn parent_window_identifier(window: &Window) -> Option<WindowIdentifier> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xlib(handle) => Some(WindowIdentifier::from_xid(handle.window)),
        RawWindowHandle::Xcb(handle) => Some(WindowIdentifier::from_xid(handle.window.get() as _)),
        _ => None,
    }
}

/// Reads the descriptor exactly as a portal backend would. Kept here so a test
/// can prove the offset and contents without duplicating file logic.
#[cfg(test)]
pub(crate) fn read_submitted_pdf(file: &NamedTempFile) -> Vec<u8> {
    use std::io::Read;

    let mut bytes = Vec::new();
    let mut source = file.as_file();
    source.read_to_end(&mut bytes).expect("read temp pdf");
    bytes
}

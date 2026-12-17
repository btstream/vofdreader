use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use ashpd::desktop::ResponseError;
use ashpd::desktop::print::{PageSet, PrintPages};
use ashpd::{Error as AshpdError, PortalError, WindowIdentifier};
use ofd_core::{OfdDocument, PageRenderer};
use tempfile::NamedTempFile;

use super::portal::{
    PortalFuture, PrintPortal, PrintTicket, Stage, classify, read_submitted_pdf, run,
};
use super::selection::PreparedPrint;
use super::{PrintFailure, PrintUiState};

/// Minimal executor: the fake portal never yields a pending future.
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(value) => return value,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[derive(Default)]
struct FakePortal {
    prepare: Mutex<Option<Result<PrintTicket, PrintFailure>>>,
    submit: Mutex<Option<Result<(), PrintFailure>>>,
    prepare_calls: AtomicUsize,
    submit_calls: AtomicUsize,
    submitted_token: Mutex<Option<u32>>,
    submitted_pdf: Mutex<Option<Vec<u8>>>,
    submitted_path: Mutex<Option<PathBuf>>,
    path_during_submit_exists: AtomicBool,
}

impl FakePortal {
    fn with(prepare: Result<PrintTicket, PrintFailure>) -> Self {
        Self {
            prepare: Mutex::new(Some(prepare)),
            submit: Mutex::new(Some(Ok(()))),
            ..Self::default()
        }
    }

    fn with_submit(mut self, submit: Result<(), PrintFailure>) -> Self {
        self.submit = Mutex::new(Some(submit));
        self
    }
}

impl PrintPortal for FakePortal {
    fn prepare_print<'a>(
        &'a self,
        _parent: Option<&'a WindowIdentifier>,
        _title: &'a str,
    ) -> PortalFuture<'a, PrintTicket> {
        Box::pin(async move {
            self.prepare_calls.fetch_add(1, Ordering::Relaxed);
            self.prepare
                .lock()
                .unwrap()
                .take()
                .expect("one prepare response")
        })
    }

    fn submit_print<'a>(
        &'a self,
        _parent: Option<&'a WindowIdentifier>,
        _title: &'a str,
        ticket: &'a PrintTicket,
        pdf: &'a NamedTempFile,
    ) -> PortalFuture<'a, ()> {
        Box::pin(async move {
            self.submit_calls.fetch_add(1, Ordering::Relaxed);
            *self.submitted_token.lock().unwrap() = Some(ticket.token);
            *self.submitted_path.lock().unwrap() = Some(pdf.path().to_path_buf());
            self.path_during_submit_exists
                .store(pdf.path().exists(), Ordering::Relaxed);
            *self.submitted_pdf.lock().unwrap() = Some(read_submitted_pdf(pdf));
            self.submit
                .lock()
                .unwrap()
                .take()
                .expect("one submit response")
        })
    }
}

fn prepared(
    print_pages: Option<PrintPages>,
    page_ranges: Option<&str>,
    page_set: Option<PageSet>,
    file_output: bool,
) -> PreparedPrint {
    PreparedPrint {
        print_pages,
        page_ranges: page_ranges.map(str::to_string),
        page_set,
        file_output,
    }
}

fn all_pages_ticket() -> PrintTicket {
    PrintTicket {
        token: 42,
        prepared: prepared(None, None, None, false),
    }
}

fn ticket_for_ranges(ranges: &str) -> PrintTicket {
    PrintTicket {
        token: 7,
        prepared: prepared(Some(PrintPages::Ranges), Some(ranges), None, true),
    }
}

#[test]
fn ui_state_is_the_single_source_for_button_and_shortcut() {
    let fresh = PrintUiState::new(false, false, false);
    assert!(!fresh.enabled);
    assert_eq!(fresh.reason, Some("请先打开 OFD 文档"));

    let loading = PrintUiState::new(true, false, false);
    assert!(!loading.enabled);
    assert_eq!(loading.reason, Some("文档渲染器尚未就绪"));

    let busy = PrintUiState::new(true, true, true);
    assert!(!busy.enabled);
    assert_eq!(busy.reason, Some("正在打印，请稍候"));

    let ready = PrintUiState::new(true, true, false);
    assert!(ready.enabled);
    assert_eq!(ready.reason, None);
}

#[test]
fn all_pages_use_the_full_document() {
    let selected = prepared(None, None, None, false)
        .selected_pages(4, 0)
        .unwrap();
    assert_eq!(selected, vec![0, 1, 2, 3]);

    let empty = prepared(None, None, None, false)
        .selected_pages(0, 0)
        .unwrap_err();
    assert!(matches!(empty, PrintFailure::Selection(_)));
}

#[test]
fn single_page_range_is_inclusive_and_zero_based() {
    let selected = prepared(Some(PrintPages::Ranges), Some("2-2"), None, false)
        .selected_pages(5, 0)
        .unwrap();
    assert_eq!(selected, vec![2]);
}

#[test]
fn non_contiguous_ranges_are_merged_in_document_order() {
    let selected = prepared(Some(PrintPages::Ranges), Some("7-8,0-1,4,1"), None, false)
        .selected_pages(10, 0)
        .unwrap();
    assert_eq!(selected, vec![0, 1, 4, 7, 8]);

    let spec = prepared(Some(PrintPages::Ranges), Some("0-2,4,9-11"), None, false)
        .selected_pages(12, 0)
        .unwrap();
    assert_eq!(spec, vec![0, 1, 2, 4, 9, 10, 11]);
}

#[test]
fn range_boundaries_are_clamped_and_out_of_bounds_is_an_error() {
    let selected = prepared(Some(PrintPages::Ranges), Some("3-99"), None, false)
        .selected_pages(5, 0)
        .unwrap();
    assert_eq!(selected, vec![3, 4]);

    let error = prepared(Some(PrintPages::Ranges), Some("9-12,20"), None, false)
        .selected_pages(5, 0)
        .unwrap_err();
    assert!(matches!(error, PrintFailure::Selection(_)));
}

#[test]
fn malformed_ranges_are_rejected() {
    for ranges in ["", "a-b", "1-", "-2", "4-2", "1,,2", "1-2-3"] {
        let error = prepared(Some(PrintPages::Ranges), Some(ranges), None, false)
            .selected_pages(5, 0)
            .unwrap_err();
        assert!(
            matches!(error, PrintFailure::Selection(_)),
            "range {ranges:?} should be rejected"
        );
    }
}

#[test]
fn missing_range_string_and_selection_are_unsupported() {
    let missing = prepared(Some(PrintPages::Ranges), None, None, false)
        .selected_pages(5, 0)
        .unwrap_err();
    assert!(matches!(missing, PrintFailure::Selection(_)));

    let selection = prepared(Some(PrintPages::Selection), None, None, false)
        .selected_pages(5, 0)
        .unwrap_err();
    assert!(matches!(selection, PrintFailure::Selection(_)));
}

#[test]
fn current_page_uses_the_captured_reader_page() {
    let selected = prepared(Some(PrintPages::Current), None, None, false)
        .selected_pages(4, 2)
        .unwrap();
    assert_eq!(selected, vec![2]);
}

#[test]
fn even_odd_page_set_for_file_output_filters_original_page_numbers() {
    let even = prepared(None, None, Some(PageSet::Even), true)
        .selected_pages(6, 0)
        .unwrap();
    assert_eq!(even, vec![1, 3, 5]);

    let odd = prepared(None, None, Some(PageSet::Odd), true)
        .selected_pages(6, 0)
        .unwrap();
    assert_eq!(odd, vec![0, 2, 4]);

    let ranged = prepared(
        Some(PrintPages::Ranges),
        Some("1-4"),
        Some(PageSet::Even),
        true,
    )
    .selected_pages(6, 0)
    .unwrap();
    assert_eq!(ranged, vec![1, 3]);
}

#[test]
fn real_printer_can_apply_parity_to_the_full_document() {
    let pages = prepared(None, None, Some(PageSet::Even), false)
        .selected_pages(6, 0)
        .unwrap();
    assert_eq!(pages, vec![0, 1, 2, 3, 4, 5]);

    let error = prepared(
        Some(PrintPages::Ranges),
        Some("1-4"),
        Some(PageSet::Even),
        false,
    )
    .selected_pages(6, 0)
    .unwrap_err();
    assert!(matches!(error, PrintFailure::Selection(_)));
    assert!(error.user_message().contains("奇数/偶数页"));
}

#[test]
fn cancellation_never_renders_or_submits() {
    let portal = FakePortal::with(Err(PrintFailure::Cancelled));
    let mut rendered = false;
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| {
        rendered = true;
        Ok(b"pdf".to_vec())
    }));

    assert_eq!(result, Err(PrintFailure::Cancelled));
    assert!(!rendered);
    assert_eq!(portal.prepare_calls.load(Ordering::Relaxed), 1);
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 0);
    assert_eq!(result.unwrap_err().user_message(), "已取消打印");
}

#[test]
fn missing_backend_is_distinct_from_cancellation() {
    let portal = FakePortal::with(Err(PrintFailure::PortalUnavailable));
    let rendered = AtomicBool::new(false);
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| {
        rendered.store(true, Ordering::Relaxed);
        Ok(b"pdf".to_vec())
    }));

    assert_eq!(result, Err(PrintFailure::PortalUnavailable));
    assert!(!rendered.load(Ordering::Relaxed));
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 0);
    let failure = result.unwrap_err();
    assert!(failure.is_error());
    assert_ne!(failure.user_message(), "已取消打印");
}

#[test]
fn selected_pages_reach_the_renderer_and_submit_once() {
    let portal = FakePortal::with(Ok(ticket_for_ranges("0,2")));
    let rendered_pages = Arc::new(Mutex::new(Vec::new()));
    let seen = rendered_pages.clone();
    let result = block_on(run(&portal, None, "打印", 5, 0, move |pages| {
        *seen.lock().unwrap() = pages.to_vec();
        Ok(b"%PDF-1.7 selected".to_vec())
    }));

    assert_eq!(result, Ok(()));
    assert_eq!(*rendered_pages.lock().unwrap(), vec![0, 2]);
    assert_eq!(portal.prepare_calls.load(Ordering::Relaxed), 1);
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        portal.submitted_pdf.lock().unwrap().as_deref(),
        Some(b"%PDF-1.7 selected".as_slice())
    );
    assert_eq!(*portal.submitted_token.lock().unwrap(), Some(7));
    assert!(portal.path_during_submit_exists.load(Ordering::Relaxed));
    let path = portal.submitted_path.lock().unwrap().clone().unwrap();
    assert!(!path.exists(), "temporary PDF must be removed after submit");
}

#[test]
fn submit_error_is_reported_and_submits_once() {
    let portal = FakePortal::with(Ok(all_pages_ticket()))
        .with_submit(Err(PrintFailure::Submit("打印机不可用".to_string())));
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| {
        Ok(b"complete pdf".to_vec())
    }));

    assert_eq!(
        result,
        Err(PrintFailure::Submit("打印机不可用".to_string()))
    );
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 1);
    assert_eq!(*portal.submitted_token.lock().unwrap(), Some(42));
    assert!(result.unwrap_err().is_error());
}

#[test]
fn selection_error_never_renders_or_submits() {
    let portal = FakePortal::with(Ok(ticket_for_ranges("99-100")));
    let rendered = AtomicBool::new(false);
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| {
        rendered.store(true, Ordering::Relaxed);
        Ok(b"pdf".to_vec())
    }));

    assert!(matches!(result, Err(PrintFailure::Selection(_))));
    assert!(!rendered.load(Ordering::Relaxed));
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 0);
}

#[test]
fn render_failure_never_submits() {
    let portal = FakePortal::with(Ok(all_pages_ticket()));
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| {
        Err("字体缺失".to_string())
    }));

    assert_eq!(result, Err(PrintFailure::Render("字体缺失".to_string())));
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 0);
    assert!(result.unwrap_err().is_error());
}

#[test]
fn empty_pdf_is_a_render_failure() {
    let portal = FakePortal::with(Ok(all_pages_ticket()));
    let result = block_on(run(&portal, None, "打印", 3, 0, |_pages| Ok(Vec::new())));

    assert_eq!(
        result,
        Err(PrintFailure::Render("生成的 PDF 为空".to_string()))
    );
    assert_eq!(portal.submit_calls.load(Ordering::Relaxed), 0);
}

fn missing_portal() -> AshpdError {
    AshpdError::PortalNotFound(
        ashpd::zbus::names::OwnedInterfaceName::try_from("org.freedesktop.portal.Print")
            .expect("interface name"),
    )
}

#[test]
fn cancelled_portal_responses_are_cancellations() {
    assert_eq!(
        classify(
            AshpdError::Response(ResponseError::Cancelled),
            Stage::Dialog
        ),
        PrintFailure::Cancelled
    );
    assert_eq!(
        classify(
            AshpdError::Portal(PortalError::WindowDestroyed("window".into())),
            Stage::Dialog
        ),
        PrintFailure::Cancelled
    );
}

#[test]
fn a_missing_portal_backend_is_not_a_cancellation() {
    let failure = classify(missing_portal(), Stage::Dialog);
    assert_eq!(failure, PrintFailure::PortalUnavailable);
    assert!(failure.is_error());
    assert!(failure.user_message().contains("打印服务不可用"));
}

#[test]
fn a_bus_without_the_portal_name_is_unavailable() {
    let failure = classify(
        AshpdError::Zbus(ashpd::zbus::Error::FDO(Box::new(
            ashpd::zbus::fdo::Error::ServiceUnknown("org.freedesktop.portal.Desktop".into()),
        ))),
        Stage::Submit,
    );
    assert_eq!(failure, PrintFailure::PortalUnavailable);
}

#[test]
fn submit_failures_keep_the_submit_stage() {
    let failure = classify(
        AshpdError::Portal(PortalError::Failed("no printer".into())),
        Stage::Submit,
    );
    match failure {
        PrintFailure::Submit(message) => assert!(message.contains("no printer")),
        other => panic!("unexpected failure: {other:?}"),
    }
}

#[test]
fn real_print_pdf_pages_reach_the_fake_portal() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../resources/pdf-match/1-1.ofd");
    let Ok(doc) = OfdDocument::open(&path) else {
        // Resource-free checkouts still get the workflow tests above.
        return;
    };
    if doc.page_count() < 3 {
        return;
    }
    let renderer = PageRenderer::new(&doc);
    let portal = FakePortal::with(Ok(ticket_for_ranges("0-0,2-2")));
    let rendered_pages = Arc::new(Mutex::new(Vec::new()));
    let seen = rendered_pages.clone();
    let page_count = doc.page_count();
    let result = block_on(run(&portal, None, "打印", page_count, 0, move |pages| {
        *seen.lock().unwrap() = pages.to_vec();
        renderer
            .render_print_pdf_pages(&doc, pages)
            .map_err(|error| error.to_string())
    }));

    assert_eq!(result, Ok(()));
    assert_eq!(*rendered_pages.lock().unwrap(), vec![0, 2]);
    let pdf = portal.submitted_pdf.lock().unwrap().clone().unwrap();
    assert!(pdf.starts_with(b"%PDF-1."));
    assert!(pdf.len() > 500, "selected-page PDF should not be empty");
    assert_eq!(
        pdf_page_count(&pdf),
        2,
        "only the two selected pages belong in the submitted PDF"
    );
    let path = portal.submitted_path.lock().unwrap().clone().unwrap();
    assert!(!path.exists(), "temporary PDF must be removed after submit");
}

fn pdf_page_count(pdf: &[u8]) -> usize {
    const PAGE_OBJECT: &[u8] = b"/Type /Page /Parent";
    pdf.windows(PAGE_OBJECT.len())
        .filter(|window| *window == PAGE_OBJECT)
        .count()
}

//! Turns the settings returned by `PreparePrint` into page indices.
//!
//! The portal returns `print-pages` and `page-ranges` with zero-based ranges.
//! The application must format exactly those pages because the current KDE
//! portal backend ignores ranges when it invokes `lpr`, and both KDE and GTK
//! file backends copy the submitted PDF unchanged. GTK/CUPS also does not
//! re-apply `GtkPrintJob` page ranges to a pre-rendered source file, so this is
//! the only page selection for the range path.
//!
//! Evidence for the backends this repository targets:
//! * GTK 3.24.52 `gtkprintbackendfile.c`: `gtk_print_backend_file_print_stream`
//!   copies `data_io` to the output file and never calls
//!   `gtk_print_job_get_page_ranges`.
//! * GTK 3.24.52 `gtkprintbackendcups.c`: `cups_printer_prepare_for_print`
//!   stores ranges on the `GtkPrintJob` only; `gtk_print_backend_cups_print_stream`
//!   serializes `gtk_print_settings_foreach` (`cups-*` keys) and the source
//!   stream, not the job's ranges. It does pass `cups-page-set` for even/odd.
//! * KDE xdg-desktop-portal-kde 6.8.3 `src/print.cpp`: the file branch copies
//!   the PDF (so copies and paper setup are not applied there), and
//!   `printArguments` has the `pages(...)` call commented out; it still passes
//!   `copies`, `page-set` through CUPS properties, and omits `media`/orientation
//!   (those are commented out in `cupsOptions`).

use ashpd::desktop::print::{PageSet, PrintPages};

use super::PrintFailure;

/// The subset of `PreparePrint` settings that affects the PDF we generate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreparedPrint {
    pub(crate) print_pages: Option<PrintPages>,
    pub(crate) page_ranges: Option<String>,
    pub(crate) page_set: Option<PageSet>,
    /// A file target instead of a printer. File backends copy the PDF as-is,
    /// so page-set filtering has to happen here if it is requested.
    pub(crate) file_output: bool,
}

impl PreparedPrint {
    /// Returns the document page indices, in printing order, for this job.
    pub(crate) fn selected_pages(
        &self,
        page_count: usize,
        current_page: usize,
    ) -> Result<Vec<usize>, PrintFailure> {
        if page_count == 0 {
            return Err(PrintFailure::Selection("文档没有可打印的页面".to_string()));
        }

        let mut pages = match self.print_pages {
            Some(PrintPages::Ranges) => {
                let ranges = self.page_ranges.as_deref().unwrap_or_default();
                parse_page_ranges(ranges, page_count)?
            }
            // Some backends have historically omitted print-pages but still
            // returned the range string. Treat that as a range request.
            None if self.page_ranges.is_some() => {
                parse_page_ranges(self.page_ranges.as_deref().unwrap_or_default(), page_count)?
            }
            Some(PrintPages::Current) => vec![current_page.min(page_count - 1)],
            Some(PrintPages::Selection) => {
                return Err(PrintFailure::Selection(
                    "后端返回了“打印选中内容”，但应用没有可格式化的选区".to_string(),
                ));
            }
            Some(PrintPages::All) | None => (0..page_count).collect(),
        };

        match self.page_set {
            None | Some(PageSet::All) => {}
            Some(set @ (PageSet::Even | PageSet::Odd)) => {
                if !self.file_output && pages.len() == page_count {
                    // The backend can apply parity to the unchanged document.
                    return Ok(pages);
                }
                if !self.file_output {
                    // CUPS would apply parity to the renumbered PDF a second time.
                    return Err(PrintFailure::Selection(
                        "页码范围与奇数/偶数页不能同时用于此打印机，请选择「所有页面」，或改用打印到文件"
                            .to_string(),
                    ));
                }
                // File backends write our PDF unchanged, so the application is
                // the only place this filter can run. Page-set is 1-based.
                pages.retain(|page| match set {
                    PageSet::Even => page % 2 == 1,
                    PageSet::Odd => page % 2 == 0,
                    PageSet::All => true,
                });
                if pages.is_empty() {
                    return Err(PrintFailure::Selection(
                        "所选页码范围与奇数/偶数页设置没有交集".to_string(),
                    ));
                }
            }
        }

        Ok(pages)
    }
}

/// Parses the portal's zero-based `0-2,4,9-11` page range syntax.
fn parse_page_ranges(spec: &str, page_count: usize) -> Result<Vec<usize>, PrintFailure> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(PrintFailure::Selection("页码范围为空".to_string()));
    }

    let mut selected = Vec::new();
    let mut seen = vec![false; page_count];
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(PrintFailure::Selection(format!("页码范围包含空项：{spec}")));
        }
        let (start, end) = match part.split_once('-') {
            Some((start, end)) => (
                parse_range_number(start.trim(), spec)?,
                parse_range_number(end.trim(), spec)?,
            ),
            None => {
                let page = parse_range_number(part, spec)?;
                (page, page)
            }
        };
        if start > end {
            return Err(PrintFailure::Selection(format!(
                "页码范围起始页大于结束页：{part}"
            )));
        }
        // A dialog cannot know the document page count, so a range may extend
        // past the end. Keep its in-document part instead of rejecting a mix of
        // valid and invalid ranges.
        if start >= page_count {
            continue;
        }
        let end = end.min(page_count - 1);
        for (page, taken) in seen.iter_mut().enumerate().take(end + 1).skip(start) {
            if !*taken {
                *taken = true;
                selected.push(page);
            }
        }
    }

    if selected.is_empty() {
        return Err(PrintFailure::Selection(format!(
            "页码范围超出文档页数（共 {page_count} 页）：{spec}"
        )));
    }
    selected.sort_unstable();
    Ok(selected)
}

fn parse_range_number(value: &str, spec: &str) -> Result<usize, PrintFailure> {
    value
        .parse::<usize>()
        .map_err(|_| PrintFailure::Selection(format!("页码范围格式无效：{spec}")))
}

//! Multi-page PDF output for printing.
//!
//! [`PageRenderer::render_print_pdf`] walks each page's `DisplayList` and
//! emits vector PDF content: text is converted to the same glyph outlines the
//! screen renderer uses, ordinary paths and gradients stay vector, and images
//! embed at their native resolution. Page boxes retain the OFD `PhysicalBox`
//! size and orientation, so mixed A4/A5/custom documents print each page
//! correctly. Text is outlined rather than set in an embedded font, so it is
//! not selectable; that keeps every glyph identical to the preview and avoids
//! subsetting CJK fonts. Repeat/reflect shadings and gradients with per-stop
//! alpha fall back to a bounded 300 dpi image because PDF shadings cannot
//! express them.

use std::collections::HashMap;

use crate::document::OfdDocument;
use crate::error::{OfdError, Result};

use super::PageRenderer;

mod page;
mod pdf;

use pdf::{Pdf, Ref};

impl PageRenderer {
    /// Renders every page of `doc` into one print-ready PDF.
    ///
    /// The output uses the OFD page size (millimetres converted to PDF
    /// points), vector paths, vector glyph outlines and embedded raster images.
    /// Per-object failures such as a missing image or an unparsable nested seal
    /// appearance are skipped exactly like the screen renderer does; page
    /// parsing errors are returned instead of producing a partial page.
    pub fn render_print_pdf(&self, doc: &OfdDocument) -> Result<Vec<u8>> {
        let pages: Vec<usize> = (0..doc.page_count()).collect();
        self.render_print_pdf_pages(doc, &pages)
    }

    /// Renders a caller-selected list of pages into one print-ready PDF.
    ///
    /// `pages` holds zero-based page indexes. The PDF contains exactly one
    /// output page per entry, in the same order, so consecutive, sparse and
    /// repeated indexes all work (repeated entries become repeated PDF pages).
    /// An empty list and indexes outside `0..doc.page_count()` are rejected
    /// before any PDF object is written.
    pub fn render_print_pdf_pages(&self, doc: &OfdDocument, pages: &[usize]) -> Result<Vec<u8>> {
        if pages.is_empty() {
            return Err(OfdError::Render("打印页码列表为空".to_string()));
        }
        let page_count = doc.page_count();
        if let Some(index) = pages.iter().copied().find(|&index| index >= page_count) {
            return Err(OfdError::InvalidValue {
                what: "page index".to_string(),
                value: index.to_string(),
            });
        }
        let mut pdf = Pdf::new();
        let catalog = pdf.reserve();
        let kids_object = pdf.reserve();
        let info = pdf.add("<< /Producer (VofdReader) /Creator (VofdReader) /Title () >>");
        // Image XObjects are shared between pages (templates repeat logos on
        // every page); resource names are assigned per page.
        let mut image_objects: HashMap<String, Ref> = HashMap::new();
        let mut kids = Vec::with_capacity(pages.len());
        for &index in pages {
            let list = doc.display_list(index)?;
            kids.push(page::build_page(
                self,
                &mut pdf,
                &list,
                kids_object,
                &mut image_objects,
            )?);
        }
        let kid_refs = kids
            .iter()
            .map(|object| object.reference())
            .collect::<Vec<_>>()
            .join(" ");
        pdf.set(
            kids_object,
            format!(
                "<< /Type /Pages /Kids [{kid_refs}] /Count {} >>",
                pages.len()
            ),
        );
        pdf.set(
            catalog,
            format!("<< /Type /Catalog /Pages {} >>", kids_object.reference()),
        );
        pdf.finish(catalog, Some(info))
    }
}

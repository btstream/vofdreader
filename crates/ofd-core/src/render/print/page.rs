//! DisplayList → PDF content.
//!
//! The converter walks the same `DisplayList` as the screen renderer: embedded
//! font glyphs are turned into paths with `text_glyph_items`, system-font
//! fallback uses the same face selection and outlines, images are decoded by
//! the shared image cache, and object/annotation grouping, clipping, blend
//! modes and opacity keep the scene graph's semantics. Geometry is written in
//! page millimetres under a y-down CTM, so print coordinates match the OFD
//! page exactly.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::io::Write as _;
use std::sync::Arc;

use resvg::tiny_skia as sk;
use resvg::usvg::{self, fontdb};

use crate::error::{OfdError, Result};
use crate::model::Color;

use super::super::PageRenderer;
use super::super::parse::blend_mode;
use super::super::raster::{
    build_path, gradient_shader, opacity_u8, round4, select_face, stroke_style, system_outline,
};
use super::super::svg::{glyph_orientation, text_glyph_items};
use super::super::types::{
    ClipShape, DisplayList, Item, Matrix, PathCmd, PathStyle, Shading, ShadingKind, ShadingSpread,
    TextStyle,
};
use super::pdf::{Pdf, Ref};

const PT_PER_MM: f64 = 72.0 / 25.4;
/// Output resolution for vector seals/SVG appearances that cannot be kept
/// vector (see `svg_image_object`). Print jobs are usually 300–600 DPI.
const SVG_RASTER_DPI: f64 = 600.0;
const SVG_RASTER_MAX_SIDE: u32 = 8192;
const SVG_RASTER_MAX_PIXELS: u64 = 32 * 1024 * 1024;
/// Only repeat/reflect shadings and gradients with per-stop alpha use this
/// fallback. 300 DPI keeps page-sized paints bounded (~9 MP for A4).
const GRADIENT_RASTER_DPI: f64 = 300.0;
const GRADIENT_RASTER_MAX_SIDE: u32 = 8192;
const GRADIENT_RASTER_MAX_PIXELS: u64 = 16 * 1024 * 1024;

type SystemGlyph = Option<(Arc<sk::Path>, f32)>;
type FontBaseKey = (String, &'static str, u16, bool);

pub(crate) fn build_page(
    renderer: &PageRenderer,
    pdf: &mut Pdf,
    list: &DisplayList,
    pages_object: Ref,
    image_objects: &mut HashMap<String, Ref>,
) -> Result<Ref> {
    if !list.size.is_valid() {
        return Err(OfdError::Render(format!(
            "页面尺寸非法：{}×{} mm",
            list.size.width, list.size.height
        )));
    }
    let page_object = pdf.reserve();
    let resources_object = pdf.reserve();
    let mut page = PageBuilder {
        renderer,
        pdf,
        resources: Resources::default(),
        resources_object,
        parent_scopes: Vec::new(),
        page: (0.0, 0.0, list.size.width, list.size.height),
        font_bases: HashMap::new(),
        fallback_faces: HashMap::new(),
        outlines: HashMap::new(),
        image_objects,
        in_form: false,
    };

    let (width, height) = (list.size.width, list.size.height);
    let mut content = Vec::new();
    // Page millimetres, y down. The matrix flips into PDF's y-up points.
    let _ = writeln!(
        content,
        "{} 0 0 {} 0 {} cm",
        f(PT_PER_MM),
        f(-PT_PER_MM),
        f(height * PT_PER_MM)
    );
    // Clip every object to the physical page, then paint the paper. Screen
    // rendering starts with the same white background.
    let _ = write!(
        content,
        "q\n0 0 {} {} re W n\n1 1 1 rg\n0 0 {} {} re f\n",
        f(width),
        f(height),
        f(width),
        f(height)
    );
    page.items(&list.items, Matrix::IDENTITY, &mut content)?;
    content.extend_from_slice(b"Q\n");

    page.resources.finish(page.pdf, resources_object)?;
    let content_object = page.pdf.add_stream("", &content)?;
    let media = format!("[0 0 {} {}]", f(width * PT_PER_MM), f(height * PT_PER_MM));
    page.pdf.set(
        page_object,
        format!(
            "<< /Type /Page /Parent {} /MediaBox {media} /Resources {} /Contents {} >>",
            pages_object.reference(),
            resources_object.reference(),
            content_object.reference()
        ),
    );
    Ok(page_object)
}

struct PageBuilder<'a> {
    renderer: &'a PageRenderer,
    pdf: &'a mut Pdf,
    resources: Resources,
    resources_object: Ref,
    /// Saved page/parent resource dictionaries while a transparency Form is
    /// being built. Keeping a stack lets nested forms get their own entirely
    /// independent `/Resources` dictionary and prevents resource-tree cycles.
    parent_scopes: Vec<(Resources, Ref)>,
    /// Page rectangle in millimetres (x, y, width, height).
    page: (f64, f64, f64, f64),
    font_bases: HashMap<FontBaseKey, Option<fontdb::ID>>,
    fallback_faces: HashMap<(fontdb::ID, char), Option<fontdb::ID>>,
    outlines: HashMap<(fontdb::ID, char), SystemGlyph>,
    /// Image XObjects are content-addressed and shared between pages.
    image_objects: &'a mut HashMap<String, Ref>,
    /// Form content uses the form's page-millimetre user space; pattern
    /// matrices there do not include the page's mm→pt flip.
    in_form: bool,
}

impl PageBuilder<'_> {
    /// Starts a fresh resource namespace for one transparency-group Form.
    fn begin_form(&mut self) {
        let parent = std::mem::take(&mut self.resources);
        let parent_object = self.resources_object;
        self.parent_scopes.push((parent, parent_object));
        self.resources = Resources::default();
        self.resources_object = self.pdf.reserve();
        self.in_form = true;
    }

    /// Fills the Form's own resource dictionary and restores the parent scope.
    fn end_form(&mut self) -> Result<Ref> {
        let child_object = self.resources_object;
        let finished = self.resources.finish(self.pdf, child_object);
        self.restore_parent_scope();
        finished?;
        Ok(child_object)
    }

    /// Restores the parent scope after a failed Form build; the whole PDF is
    /// discarded by the caller, so the unused reserved object stays empty.
    fn abort_form(&mut self) {
        self.restore_parent_scope();
    }

    fn restore_parent_scope(&mut self) {
        let (parent, parent_object) = self
            .parent_scopes
            .pop()
            .expect("a form scope is always pushed before it is restored");
        self.resources = parent;
        self.resources_object = parent_object;
        self.in_form = !self.parent_scopes.is_empty();
    }

    fn items(&mut self, items: &[Item], parent: Matrix, out: &mut Vec<u8>) -> Result<()> {
        for item in items {
            self.item(item, parent, out)?;
        }
        Ok(())
    }

    fn item(&mut self, item: &Item, parent: Matrix, out: &mut Vec<u8>) -> Result<()> {
        match item {
            Item::Path {
                transform,
                cmds,
                style,
            } => self.path(cmds, style, parent.compose(*transform), out)?,
            Item::Text { .. } => {
                if let Some(converted) = text_glyph_items(item, &self.renderer.glyph_fonts) {
                    for item in &converted {
                        self.item(item, parent, out)?;
                    }
                    return Ok(());
                }
                let Item::Text {
                    transform,
                    chars,
                    style,
                    ..
                } = item
                else {
                    return Ok(());
                };
                self.system_text(parent.compose(*transform), chars, style, out)?;
            }
            Item::Image {
                transform,
                width,
                height,
                mime,
                data,
                blend,
                clip,
            } => {
                self.image(
                    parent.compose(*transform),
                    (*width, *height),
                    mime,
                    data,
                    blend.as_deref(),
                    *clip,
                    out,
                )?;
            }
            Item::Group {
                transform,
                items,
                opacity,
            } => {
                let alpha = opacity_u8(*opacity);
                if alpha == 0 {
                    return Ok(());
                }
                let matrix = parent.compose(*transform);
                if alpha < 255 {
                    // Group opacity applies to the composited result, not to
                    // each child separately; a transparency-group form keeps
                    // overlapping children from darkening each other. The form
                    // gets its own resource dictionary: it must contain only
                    // its children, never the page dictionary that references
                    // the form itself.
                    let mut form = Vec::new();
                    self.begin_form();
                    let rendered = self.items(items, matrix, &mut form);
                    let form_resources = match rendered {
                        Ok(()) => self.end_form()?,
                        Err(error) => {
                            self.abort_form();
                            return Err(error);
                        }
                    };
                    let form = self.form_object(&form, form_resources)?;
                    let gs = self.resources.extgstate(self.pdf, alpha, None)?;
                    let name = self.resources.form(form);
                    let _ = writeln!(out, "q /{gs} gs /{name} Do Q");
                } else {
                    self.items(items, matrix, out)?;
                }
            }
            Item::Clip { regions, items } => {
                let mut clip = String::new();
                let mut any = false;
                for region in regions {
                    let (path, even_odd) = clip_region(region, parent);
                    if path.is_empty() {
                        // A region with no visible outline masks everything.
                        return Ok(());
                    }
                    clip.push_str(&path);
                    clip.push_str(if even_odd { "W* n\n" } else { "W n\n" });
                    any = true;
                }
                if !any {
                    return Ok(());
                }
                out.extend_from_slice(b"q\n");
                out.extend_from_slice(clip.as_bytes());
                self.items(items, parent, out)?;
                out.extend_from_slice(b"Q\n");
            }
        }
        Ok(())
    }

    fn path(
        &mut self,
        cmds: &[PathCmd],
        style: &PathStyle,
        matrix: Matrix,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let Some(path) = build_path(cmds) else {
            return Ok(());
        };
        let bounds = path.bounds();
        if style.fill
            && bounds.width() > 0.0
            && bounds.height() > 0.0
            && let Some(paint) = self.fill_paint(style)
        {
            match paint {
                Paint::RasterGradient { shading } => {
                    self.raster_gradient(&path, style, matrix, shading, false, out)?;
                }
                paint => {
                    out.extend_from_slice(b"q\n");
                    self.matrix(out, matrix);
                    self.fill_setup(out, &paint, matrix)?;
                    write_path(out, &path);
                    out.extend_from_slice(if style.even_odd { b"f*\n" } else { b"f\n" });
                    out.extend_from_slice(b"Q\n");
                }
            }
        }
        if style.stroke
            && let Some(paint) = self.stroke_paint(style)
            && stroke_width(style) > 0.0
        {
            match paint {
                Paint::RasterGradient { shading } => {
                    self.raster_gradient(&path, style, matrix, shading, true, out)?;
                }
                paint => {
                    out.extend_from_slice(b"q\n");
                    self.matrix(out, matrix);
                    self.stroke_setup(out, &paint, matrix)?;
                    write_stroke_style(out, style);
                    write_path(out, &path);
                    out.extend_from_slice(b"S\n");
                    out.extend_from_slice(b"Q\n");
                }
            }
        }
        Ok(())
    }

    fn matrix(&self, out: &mut Vec<u8>, matrix: Matrix) {
        let _ = writeln!(
            out,
            "{} {} {} {} {} {} cm",
            f(matrix.a),
            f(matrix.b),
            f(matrix.c),
            f(matrix.d),
            f(matrix.e),
            f(matrix.f)
        );
    }

    fn fill_paint<'a>(&self, style: &'a PathStyle) -> Option<Paint<'a>> {
        if !style.fill {
            return None;
        }
        let opacity = style.opacity;
        if let Some(shading) = style.fill_shading.as_ref() {
            match shading_paint(shading, opacity) {
                ShadingPaint::Solid { color, alpha } => {
                    return Some(Paint::Solid { color, alpha });
                }
                ShadingPaint::Gradient { alpha } => {
                    if shading.spread != ShadingSpread::Pad || alpha.is_none() {
                        return Some(Paint::RasterGradient { shading });
                    }
                    if let Some(alpha) = alpha
                        && shading_dict(shading).is_some()
                    {
                        return Some(Paint::Gradient { shading, alpha });
                    }
                }
                ShadingPaint::None => {}
            }
        }
        style.fill_color.map(|color| Paint::Solid {
            color,
            alpha: combined_alpha(color.a, opacity),
        })
    }

    fn stroke_paint<'a>(&self, style: &'a PathStyle) -> Option<Paint<'a>> {
        if !style.stroke {
            return None;
        }
        let opacity = style.opacity;
        if let Some(shading) = style.stroke_shading.as_ref() {
            match shading_paint(shading, opacity) {
                ShadingPaint::Solid { color, alpha } => {
                    return Some(Paint::Solid { color, alpha });
                }
                ShadingPaint::Gradient { alpha } => {
                    if shading.spread != ShadingSpread::Pad || alpha.is_none() {
                        return Some(Paint::RasterGradient { shading });
                    }
                    if let Some(alpha) = alpha
                        && shading_dict(shading).is_some()
                    {
                        return Some(Paint::Gradient { shading, alpha });
                    }
                }
                ShadingPaint::None => {}
            }
        }
        style.stroke_color.map(|color| Paint::Solid {
            color,
            alpha: combined_alpha(color.a, opacity),
        })
    }

    fn fill_setup(&mut self, out: &mut Vec<u8>, paint: &Paint<'_>, matrix: Matrix) -> Result<()> {
        match paint {
            Paint::Solid { color, alpha } => {
                self.alpha(out, *alpha)?;
                let _ = writeln!(
                    out,
                    "{} {} {} rg",
                    f(f64::from(color.r) / 255.0),
                    f(f64::from(color.g) / 255.0),
                    f(f64::from(color.b) / 255.0)
                );
            }
            Paint::Gradient { shading, alpha } => {
                self.alpha(out, *alpha)?;
                match self.gradient_pattern(shading, matrix)? {
                    Some(pattern) => {
                        let _ = writeln!(out, "/Pattern cs /{pattern} scn");
                    }
                    None => {
                        let _ = writeln!(out, "0 0 0 rg");
                    }
                }
            }
            Paint::RasterGradient { .. } => {
                unreachable!("raster gradients are painted as images")
            }
        }
        Ok(())
    }

    fn stroke_setup(&mut self, out: &mut Vec<u8>, paint: &Paint<'_>, matrix: Matrix) -> Result<()> {
        match paint {
            Paint::Solid { color, alpha } => {
                self.alpha(out, *alpha)?;
                let _ = writeln!(
                    out,
                    "{} {} {} RG",
                    f(f64::from(color.r) / 255.0),
                    f(f64::from(color.g) / 255.0),
                    f(f64::from(color.b) / 255.0)
                );
            }
            Paint::Gradient { shading, alpha } => {
                self.alpha(out, *alpha)?;
                match self.gradient_pattern(shading, matrix)? {
                    Some(pattern) => {
                        let _ = writeln!(out, "/Pattern CS /{pattern} SCN");
                    }
                    None => {
                        let _ = writeln!(out, "0 0 0 RG");
                    }
                }
            }
            Paint::RasterGradient { .. } => {
                unreachable!("raster gradients are painted as images")
            }
        }
        Ok(())
    }

    /// PDF shadings clamp at their ends and carry one alpha constant. OFD
    /// `MapType=Repeat/Reflect` gradients and gradients with per-stop alpha
    /// therefore fall back to a small image painted by the same tiny-skia
    /// shader as the screen renderer. This keeps those rare paints faithful
    /// instead of silently clamping or flattening their alpha.
    fn raster_gradient(
        &mut self,
        path: &sk::Path,
        style: &PathStyle,
        matrix: Matrix,
        shading: &Shading,
        stroke: bool,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let stroke = stroke.then(|| stroke_style(style)).flatten();
        let mut rect = path.bounds();
        if let Some(stroke) = &stroke {
            let reach = stroke.width * stroke.miter_limit.max(1.0) + stroke.width;
            let Some(expanded) = sk::Rect::from_ltrb(
                rect.left() - reach,
                rect.top() - reach,
                rect.right() + reach,
                rect.bottom() + reach,
            ) else {
                return Ok(());
            };
            rect = expanded;
        }
        // One millimetre of transparent margin keeps the path's antialiasing
        // from being cut by the image bounds.
        let x0 = f64::from(rect.left()) - 1.0;
        let y0 = f64::from(rect.top()) - 1.0;
        let x1 = f64::from(rect.right()) + 1.0;
        let y1 = f64::from(rect.bottom()) + 1.0;
        let width = (x1 - x0).max(1e-3);
        let height = (y1 - y0).max(1e-3);
        let Some(((pixels_w, pixels_h), scale)) = raster_size(width, height) else {
            return Ok(());
        };

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for point in path.points() {
            point.x.to_bits().hash(&mut hasher);
            point.y.to_bits().hash(&mut hasher);
        }
        style.cap.hash(&mut hasher);
        style.join.hash(&mut hasher);
        for dash in &style.dash {
            dash.to_bits().hash(&mut hasher);
        }
        let key = format!(
            "gradient:{}:{}:{}:{}:{}:{}:{}:{:x}",
            shading_key(shading),
            f(style.opacity),
            stroke.is_some(),
            style.even_odd,
            f(stroke_width(style)),
            f(x0),
            f(y0),
            hasher.finish()
        );
        let object = if let Some(object) = self.image_objects.get(&key) {
            *object
        } else {
            let Some(mut pixmap) = sk::Pixmap::new(pixels_w, pixels_h) else {
                return Ok(());
            };
            let Some(shader) = gradient_shader(shading, style.opacity) else {
                return Ok(());
            };
            let paint = sk::Paint {
                shader,
                anti_alias: true,
                ..sk::Paint::default()
            };
            let transform = sk::Transform::from_row(
                scale as f32,
                0.0,
                0.0,
                scale as f32,
                -(x0 as f32) * scale as f32,
                -(y0 as f32) * scale as f32,
            );
            match &stroke {
                Some(stroke) => pixmap.stroke_path(path, &paint, stroke, transform, None),
                None => pixmap.fill_path(
                    path,
                    &paint,
                    if style.even_odd {
                        sk::FillRule::EvenOdd
                    } else {
                        sk::FillRule::Winding
                    },
                    transform,
                    None,
                ),
            }
            let object = write_image_object(self.pdf, &pixmap)?;
            self.image_objects.insert(key.clone(), object);
            object
        };
        let name = self.resources.image(&key, object);
        out.extend_from_slice(b"q\n");
        self.matrix(out, matrix);
        let _ = writeln!(
            out,
            "{} 0 0 {} {} {} cm\n/{name} Do\nQ",
            f(width),
            f(-height),
            f(x0),
            f(y0 + height)
        );
        Ok(())
    }

    fn alpha(&mut self, out: &mut Vec<u8>, alpha: u8) -> Result<()> {
        if alpha < 255 {
            let gs = self.resources.extgstate(self.pdf, alpha, None)?;
            let _ = writeln!(out, "/{gs} gs");
        }
        Ok(())
    }

    fn blend(&mut self, out: &mut Vec<u8>, blend: Option<&str>) -> Result<()> {
        let Some(blend) = blend.and_then(blend_mode) else {
            return Ok(());
        };
        let gs = self.resources.extgstate(self.pdf, 255, Some(blend))?;
        let _ = writeln!(out, "/{gs} gs");
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn image(
        &mut self,
        matrix: Matrix,
        (width, height): (f64, f64),
        mime: &str,
        data: &[u8],
        blend: Option<&str>,
        clip: Option<(f64, f64, f64, f64)>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if !(width > 0.0 && height > 0.0) {
            return Ok(());
        }
        // Clip in image-local millimetres, intersected with the image box.
        let clip = clip.map(|(x, y, w, h)| {
            let x0 = x.max(0.0);
            let y0 = y.max(0.0);
            let x1 = (x + w).min(width);
            let y1 = (y + h).min(height);
            (x0, y0, x1 - x0, y1 - y0)
        });
        if clip.is_some_and(|(_, _, w, h)| w <= 0.0 || h <= 0.0) {
            return Ok(());
        }
        let name = if mime == "image/svg+xml" {
            self.svg_image_object(data, width, height)
        } else {
            self.raster_image_object(data)
        };
        let Some(name) = name else {
            return Ok(());
        };
        out.extend_from_slice(b"q\n");
        self.matrix(out, matrix);
        if let Some((x, y, w, h)) = clip {
            let _ = writeln!(out, "{} {} {} {} re W n", f(x), f(y), f(w), f(h));
        }
        self.blend(out, blend)?;
        // PDF images are painted into the unit square; a negative height puts
        // the first image row at the top of this y-down space.
        let _ = writeln!(
            out,
            "{} 0 0 {} 0 {} cm\n/{name} Do\nQ",
            f(width),
            f(-height),
            f(height)
        );
        Ok(())
    }

    fn raster_image_object(&mut self, data: &[u8]) -> Option<String> {
        let key = image_key(data, "raster", 0, 0);
        if let Some(name) = self.resources.image_name(&key) {
            return Some(name);
        }
        let image = self
            .renderer
            .image_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_decode(data, &self.renderer.image_cache_limit)?;
        let object = if let Some(object) = self.image_objects.get(&key) {
            *object
        } else {
            let object = write_image_object(self.pdf, &image).ok()?;
            self.image_objects.insert(key.clone(), object);
            object
        };
        Some(self.resources.image(&key, object))
    }

    fn svg_image_object(&mut self, data: &[u8], width: f64, height: f64) -> Option<String> {
        let options = usvg::Options {
            fontdb: self.renderer.fontdb.clone(),
            font_size: 12.0,
            ..Default::default()
        };
        let tree = usvg::Tree::from_data(data, &options).ok()?;
        let (pixels, sx, sy) =
            raster_pixels(width, height, tree.size().width(), tree.size().height())?;
        let key = image_key(data, "svg", pixels.0, pixels.1);
        if let Some(name) = self.resources.image_name(&key) {
            return Some(name);
        }
        let object = if let Some(object) = self.image_objects.get(&key) {
            *object
        } else {
            let mut pixmap = sk::Pixmap::new(pixels.0, pixels.1)?;
            resvg::render(
                &tree,
                sk::Transform::from_scale(sx as f32, sy as f32),
                &mut pixmap.as_mut(),
            );
            let object = write_image_object(self.pdf, &pixmap).ok()?;
            self.image_objects.insert(key.clone(), object);
            object
        };
        Some(self.resources.image(&key, object))
    }

    fn form_object(&mut self, content: &[u8], resources: Ref) -> Result<Ref> {
        let (x, y, w, h) = self.page;
        let dict = format!(
            "/Type /XObject /Subtype /Form /BBox [{} {} {} {}] /Resources {} /Group << /Type /Group /S /Transparency /CS /DeviceRGB /I true >>",
            f(x - 2.0),
            f(y - 2.0),
            f(x + w + 2.0),
            f(y + h + 2.0),
            resources.reference()
        );
        self.pdf.add_stream(&dict, content)
    }

    fn gradient_pattern(&mut self, shading: &Shading, matrix: Matrix) -> Result<Option<String>> {
        let Some(dict) = shading_dict(shading) else {
            return Ok(None);
        };
        // Pattern space is the user space in which the pattern is used: page
        // points for page content, page millimetres inside a form (our forms
        // use identity matrices). A "60 unit" ramp must therefore be mapped
        // through the page's mm→pt flip only at page level.
        let (ba, bb, bc, bd, be, bf) = if self.in_form {
            (1.0, 0.0, 0.0, 1.0, 0.0, 0.0)
        } else {
            let scale = PT_PER_MM;
            let height = self.page.3 * scale;
            (scale, 0.0, 0.0, -scale, 0.0, height)
        };
        let pattern_matrix = format!(
            "{} {} {} {} {} {}",
            f(ba * matrix.a + bc * matrix.b),
            f(bb * matrix.a + bd * matrix.b),
            f(ba * matrix.c + bc * matrix.d),
            f(bb * matrix.c + bd * matrix.d),
            f(ba * matrix.e + bc * matrix.f + be),
            f(bb * matrix.e + bd * matrix.f + bf)
        );
        let key = format!("{pattern_matrix}:{}", shading_key(shading));
        if let Some(name) = self.resources.pattern_name(&key) {
            return Ok(Some(name));
        }
        let object = self.pdf.add(format!(
            "<< /Type /Pattern /PatternType 2 /Matrix [{pattern_matrix}] /Shading {dict} >>"
        ));
        Ok(Some(self.resources.pattern(&key, object)))
    }

    fn system_text(
        &mut self,
        transform: Matrix,
        chars: &[super::super::types::PositionedChar],
        style: &TextStyle,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let family = self
            .renderer
            .font_aliases
            .get(&style.font_key)
            .cloned()
            .unwrap_or_else(|| style.font_family.clone());
        let generic = if style.font_family.contains("Courier") {
            "monospace"
        } else {
            "serif"
        };
        let weight = if style.weight == 400 {
            400
        } else {
            style.weight.clamp(100, 900)
        };
        let base_key = (family, generic, weight, style.italic);
        let base = *self
            .font_bases
            .entry(base_key.clone())
            .or_insert_with(|| query_face(self.renderer, &base_key));
        let Some(base) = base else {
            return Ok(());
        };
        let orientation = glyph_orientation(style);
        let fill = (style.paint.fill && style.color.a > 0)
            .then_some(combined_alpha(style.color.a, style.opacity))
            .map(|alpha| (style.color, alpha));
        let stroke = style
            .paint
            .stroke
            .then_some(style.paint.stroke_color)
            .flatten()
            .filter(|color| color.a > 0)
            .map(|color| (color, combined_alpha(color.a, style.opacity)));
        let stroke_width = round4(style.paint.line_width) as f32;

        for positioned in chars {
            if positioned.ch.is_whitespace() || positioned.ch.is_control() {
                continue;
            }
            let face = *self
                .fallback_faces
                .entry((base, positioned.ch))
                .or_insert_with(|| select_face(&self.renderer.fontdb, base, positioned.ch));
            let Some(face) = face else {
                continue;
            };
            let glyph = self
                .outlines
                .entry((face, positioned.ch))
                .or_insert_with(|| system_outline(&self.renderer.fontdb, face, positioned.ch))
                .clone();
            let Some((path, units_per_em)) = glyph else {
                continue;
            };
            let scale = style.font_size / f64::from(units_per_em);
            let Some(local) = path
                .as_ref()
                .clone()
                .transform(sk::Transform::from_scale(scale as f32, -scale as f32))
            else {
                continue;
            };
            let space = transform
                .compose(Matrix::translate(positioned.x, positioned.y))
                .compose(orientation);

            if let Some((color, alpha)) = fill {
                out.extend_from_slice(b"q\n");
                self.matrix(out, space);
                self.alpha(out, alpha)?;
                let _ = writeln!(
                    out,
                    "{} {} {} rg",
                    f(f64::from(color.r) / 255.0),
                    f(f64::from(color.g) / 255.0),
                    f(f64::from(color.b) / 255.0)
                );
                write_path(out, &local);
                out.extend_from_slice(b"f\nQ\n");
            }
            if let Some((color, alpha)) = stroke
                && stroke_width > 0.0
            {
                out.extend_from_slice(b"q\n");
                self.matrix(out, space);
                self.alpha(out, alpha)?;
                let _ = writeln!(
                    out,
                    "{} {} {} RG {} w 4 M 0 J 0 j",
                    f(f64::from(color.r) / 255.0),
                    f(f64::from(color.g) / 255.0),
                    f(f64::from(color.b) / 255.0),
                    f(f64::from(stroke_width))
                );
                write_path(out, &local);
                out.extend_from_slice(b"S\nQ\n");
            }
        }
        Ok(())
    }
}

enum Paint<'a> {
    Solid {
        color: Color,
        alpha: u8,
    },
    Gradient {
        shading: &'a Shading,
        alpha: u8,
    },
    /// A PDF shading cannot repeat/reflect, and its function carries a single
    /// constant alpha. For those two cases the fill is rasterized with the
    /// same tiny-skia shader the screen renderer uses (see `raster_gradient`).
    RasterGradient {
        shading: &'a Shading,
    },
}

enum ShadingPaint {
    None,
    Solid { color: Color, alpha: u8 },
    Gradient { alpha: Option<u8> },
}

/// Mirrors `path::gradient_shader`'s fallbacks: degenerate linear shadings
/// become their last stop, invalid radial shadings fall back to the plain
/// colour, and empty stop lists draw nothing.
fn shading_paint(shading: &Shading, opacity: f64) -> ShadingPaint {
    let stops = shading.resolved_stops();
    if stops.is_empty() {
        return ShadingPaint::None;
    }
    let last = stops[stops.len() - 1].1;
    if stops.len() == 1 {
        return ShadingPaint::Solid {
            color: last,
            alpha: combined_alpha(last.a, opacity),
        };
    }
    let alpha = gradient_alpha(shading, &stops, opacity);
    match shading.kind {
        ShadingKind::Axial { start, end } => {
            if (end.0 - start.0).hypot(end.1 - start.1) < 1e-6 {
                ShadingPaint::Solid {
                    color: last,
                    alpha: combined_alpha(last.a, opacity),
                }
            } else {
                ShadingPaint::Gradient { alpha }
            }
        }
        ShadingKind::Radial { radius, .. } => {
            if radius <= 0.0 {
                ShadingPaint::None
            } else {
                ShadingPaint::Gradient { alpha }
            }
        }
    }
}

/// A PDF shading function has one constant alpha. Return `Some` when every
/// stop agrees (the common case), or `None` when the paint must be rasterized
/// to preserve a fading gradient.
///
/// Transparent guard stops inserted by `resolved_stops` at a non-extended end
/// are a PDF clipping detail, not a real fade: `Extend [false …]` already
/// leaves that side unpainted, so they do not force the image fallback.
fn gradient_alpha(shading: &Shading, stops: &[(f64, Color)], opacity: f64) -> Option<u8> {
    if stops.is_empty() {
        return Some(opacity_u8(opacity));
    }
    let guard_start = !shading.extend_start
        && stops.len() > 1
        && stops[0].1.a == 0
        && stops[1].0 - stops[0].0 <= 1e-3;
    let guard_end = !shading.extend_end
        && stops.len() > 1
        && stops[stops.len() - 1].1.a == 0
        && stops[stops.len() - 1].0 - stops[stops.len() - 2].0 <= 1e-3;
    let mut alpha = None;
    for (index, (_, color)) in stops.iter().enumerate() {
        if (guard_start && index == 0) || (guard_end && index + 1 == stops.len()) {
            continue;
        }
        let value = combined_alpha(color.a, opacity);
        match alpha {
            None => alpha = Some(value),
            Some(previous) if previous != value => return None,
            Some(_) => {}
        }
    }
    alpha.or(Some(opacity_u8(opacity)))
}

fn combined_alpha(alpha: u8, opacity: f64) -> u8 {
    (round4(f64::from(alpha) / 255.0 * opacity).clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

fn stroke_width(style: &PathStyle) -> f64 {
    round4(style.line_width)
}

fn write_stroke_style(out: &mut Vec<u8>, style: &PathStyle) {
    let width = stroke_width(style);
    let cap = match style.cap.to_ascii_lowercase().as_str() {
        "round" => 1,
        "square" => 2,
        _ => 0,
    };
    let join = match style.join.to_ascii_lowercase().as_str() {
        "round" => 1,
        "bevel" => 2,
        _ => 0,
    };
    let _ = writeln!(out, "{} w 4 M {cap} J {join} j", f(width));
    let dash: Vec<f64> = style.dash.iter().map(|value| round4(*value)).collect();
    if dash.is_empty()
        || dash.iter().any(|value| value.is_sign_negative())
        || dash.iter().sum::<f64>() <= 0.0
    {
        out.extend_from_slice(b"[] 0 d\n");
        return;
    }
    let mut dash = dash;
    if dash.len() % 2 == 1 {
        let copy = dash.clone();
        dash.extend(copy);
    }
    let list = dash
        .iter()
        .map(|value| f(*value))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = writeln!(out, "[{list}] 0 d");
}

fn write_path(out: &mut Vec<u8>, path: &sk::Path) {
    let mut current = sk::Point::zero();
    for segment in path.segments() {
        match segment {
            sk::PathSegment::MoveTo(point) => {
                let _ = writeln!(out, "{} {} m", f(f64::from(point.x)), f(f64::from(point.y)));
                current = point;
            }
            sk::PathSegment::LineTo(point) => {
                let _ = writeln!(out, "{} {} l", f(f64::from(point.x)), f(f64::from(point.y)));
                current = point;
            }
            sk::PathSegment::QuadTo(control, end) => {
                let c1 = (
                    current.x + 2.0 / 3.0 * (control.x - current.x),
                    current.y + 2.0 / 3.0 * (control.y - current.y),
                );
                let c2 = (
                    end.x + 2.0 / 3.0 * (control.x - end.x),
                    end.y + 2.0 / 3.0 * (control.y - end.y),
                );
                let _ = writeln!(
                    out,
                    "{} {} {} {} {} {} c",
                    f(f64::from(c1.0)),
                    f(f64::from(c1.1)),
                    f(f64::from(c2.0)),
                    f(f64::from(c2.1)),
                    f(f64::from(end.x)),
                    f(f64::from(end.y))
                );
                current = end;
            }
            sk::PathSegment::CubicTo(control1, control2, end) => {
                let _ = writeln!(
                    out,
                    "{} {} {} {} {} {} c",
                    f(f64::from(control1.x)),
                    f(f64::from(control1.y)),
                    f(f64::from(control2.x)),
                    f(f64::from(control2.y)),
                    f(f64::from(end.x)),
                    f(f64::from(end.y))
                );
                current = end;
            }
            sk::PathSegment::Close => out.extend_from_slice(b"h\n"),
        }
    }
}

/// Builds one clip region in page space. A region is the union of its
/// outlines, so all subpaths go into one path. OFD clip shapes in the corpus
/// use a single fill rule; if a region mixes even-odd and non-zero shapes,
/// even-odd is the one rule that can still be represented in a single PDF
/// path (a mixed-rule union would need a soft mask).
fn clip_region(shapes: &[ClipShape], parent: Matrix) -> (String, bool) {
    let mut out = String::new();
    let mut even_odd = false;
    for shape in shapes {
        even_odd |= shape.even_odd;
        let Some(path) = build_path(&shape.cmds) else {
            continue;
        };
        let matrix = parent.compose(shape.transform);
        let mut current = sk::Point::zero();
        for segment in path.segments() {
            match segment {
                sk::PathSegment::MoveTo(point) => {
                    let (x, y) = matrix.transform_point(f64::from(point.x), f64::from(point.y));
                    let _ = writeln!(out, "{} {} m", f(x), f(y));
                    current = point;
                }
                sk::PathSegment::LineTo(point) => {
                    let (x, y) = matrix.transform_point(f64::from(point.x), f64::from(point.y));
                    let _ = writeln!(out, "{} {} l", f(x), f(y));
                    current = point;
                }
                sk::PathSegment::QuadTo(control, end) => {
                    let c1 = (
                        current.x + 2.0 / 3.0 * (control.x - current.x),
                        current.y + 2.0 / 3.0 * (control.y - current.y),
                    );
                    let c2 = (
                        end.x + 2.0 / 3.0 * (control.x - end.x),
                        end.y + 2.0 / 3.0 * (control.y - end.y),
                    );
                    let (x1, y1) = matrix.transform_point(f64::from(c1.0), f64::from(c1.1));
                    let (x2, y2) = matrix.transform_point(f64::from(c2.0), f64::from(c2.1));
                    let (x, y) = matrix.transform_point(f64::from(end.x), f64::from(end.y));
                    let _ = writeln!(
                        out,
                        "{} {} {} {} {} {} c",
                        f(x1),
                        f(y1),
                        f(x2),
                        f(y2),
                        f(x),
                        f(y)
                    );
                    current = end;
                }
                sk::PathSegment::CubicTo(c1, c2, end) => {
                    let (x1, y1) = matrix.transform_point(f64::from(c1.x), f64::from(c1.y));
                    let (x2, y2) = matrix.transform_point(f64::from(c2.x), f64::from(c2.y));
                    let (x, y) = matrix.transform_point(f64::from(end.x), f64::from(end.y));
                    let _ = writeln!(
                        out,
                        "{} {} {} {} {} {} c",
                        f(x1),
                        f(y1),
                        f(x2),
                        f(y2),
                        f(x),
                        f(y)
                    );
                    current = end;
                }
                sk::PathSegment::Close => out.push_str("h\n"),
            }
        }
    }
    (out, even_odd)
}

fn query_face(
    renderer: &PageRenderer,
    (family, generic, weight, italic): &FontBaseKey,
) -> Option<fontdb::ID> {
    let generic = if *generic == "monospace" {
        fontdb::Family::Monospace
    } else {
        fontdb::Family::Serif
    };
    renderer.fontdb.query(&fontdb::Query {
        families: &[
            fontdb::Family::Name(family),
            fontdb::Family::Name("Source Han Serif CN"),
            fontdb::Family::Name("Noto Serif CJK SC"),
            generic,
            fontdb::Family::Serif,
        ],
        weight: fontdb::Weight(*weight),
        stretch: fontdb::Stretch::Normal,
        style: if *italic {
            fontdb::Style::Italic
        } else {
            fontdb::Style::Normal
        },
    })
}

fn image_key(data: &[u8], kind: &str, width: u32, height: u32) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    format!(
        "{kind}:{:016x}:{}:{width}x{height}",
        hasher.finish(),
        data.len()
    )
}

fn raster_size(width_mm: f64, height_mm: f64) -> Option<((u32, u32), f64)> {
    let mut dpi = GRADIENT_RASTER_DPI;
    loop {
        let px_x = (width_mm * dpi / 25.4).ceil().max(1.0);
        let px_y = (height_mm * dpi / 25.4).ceil().max(1.0);
        if px_x <= f64::from(GRADIENT_RASTER_MAX_SIDE)
            && px_y <= f64::from(GRADIENT_RASTER_MAX_SIDE)
            && px_x * px_y <= GRADIENT_RASTER_MAX_PIXELS as f64
        {
            return Some(((px_x as u32, px_y as u32), dpi / 25.4));
        }
        dpi *= 0.75;
        if dpi < 48.0 {
            return None;
        }
    }
}

fn raster_pixels(
    width_mm: f64,
    height_mm: f64,
    tree_width: f32,
    tree_height: f32,
) -> Option<((u32, u32), f64, f64)> {
    if !(width_mm > 0.0 && height_mm > 0.0 && tree_width > 0.0 && tree_height > 0.0) {
        return None;
    }
    let mut dpi = SVG_RASTER_DPI;
    loop {
        let px_x = (width_mm * dpi / 25.4).ceil().max(1.0);
        let px_y = (height_mm * dpi / 25.4).ceil().max(1.0);
        if px_x <= f64::from(SVG_RASTER_MAX_SIDE)
            && px_y <= f64::from(SVG_RASTER_MAX_SIDE)
            && px_x * px_y <= SVG_RASTER_MAX_PIXELS as f64
        {
            let w = px_x as u32;
            let h = px_y as u32;
            return Some((
                (w, h),
                px_x / f64::from(tree_width),
                px_y / f64::from(tree_height),
            ));
        }
        dpi *= 0.75;
        if dpi < 48.0 {
            return None;
        }
    }
}

fn write_image_object(pdf: &mut Pdf, pixmap: &sk::Pixmap) -> Result<Ref> {
    let (width, height) = (pixmap.width(), pixmap.height());
    let pixels = pixmap.data();
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    let mut alpha = Vec::new();
    let mut has_alpha = false;
    for pixel in pixels.as_chunks::<4>().0 {
        let a = pixel[3];
        if a == 255 {
            rgb.extend_from_slice(&pixel[..3]);
            if has_alpha {
                alpha.push(255);
            }
        } else {
            if !has_alpha {
                has_alpha = true;
                alpha = Vec::with_capacity(width as usize * height as usize);
                for previous in rgb.as_chunks::<3>().0 {
                    let _ = previous;
                    alpha.push(255);
                }
            }
            let un = |value: u8| -> u8 {
                if a == 0 {
                    0
                } else {
                    ((u32::from(value) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8
                }
            };
            rgb.push(un(pixel[0]));
            rgb.push(un(pixel[1]));
            rgb.push(un(pixel[2]));
            alpha.push(a);
        }
    }
    let smask = if has_alpha {
        Some(
            pdf.add_stream(
                &format!(
                    "/Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceGray /BitsPerComponent 8"
                ),
                &alpha,
            )?,
        )
    } else {
        None
    };
    let extra = smask
        .map(|object| format!(" /SMask {}", object.reference()))
        .unwrap_or_default();
    pdf.add_stream(
        &format!(
            "/Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceRGB /BitsPerComponent 8{extra}"
        ),
        &rgb,
    )
}

fn shading_dict(shading: &Shading) -> Option<String> {
    let mut stops = shading.resolved_stops();
    if stops.is_empty() {
        return None;
    }
    // PDF functions cover the whole shading domain. The renderer pads the
    // first/last colour for the same positions, so bracket the ramp here.
    if stops[0].0 > 0.0 {
        stops.insert(0, (0.0, stops[0].1));
    }
    if stops[stops.len() - 1].0 < 1.0 {
        let last = stops[stops.len() - 1].1;
        stops.push((1.0, last));
    }
    let mut cleaned: Vec<(f64, Color)> = Vec::with_capacity(stops.len());
    for (position, color) in stops {
        let mut position = position.clamp(0.0, 1.0);
        if let Some(last) = cleaned.last()
            && position <= last.0
        {
            // PDF ramp functions are continuous; a duplicate stop is a hard
            // colour step, kept as a very short ramp instead of dropping the
            // earlier colour.
            position = last.0 + 1e-5;
            if position > 1.0 {
                continue;
            }
        }
        if position > cleaned.last().map_or(-1.0, |last| last.0) {
            cleaned.push((position, color));
        }
    }
    if cleaned.len() < 2 {
        return None;
    }

    let functions: Vec<String> = cleaned
        .windows(2)
        .map(|pair| {
            let c0 = pair[0].1;
            let c1 = pair[1].1;
            format!(
                "<< /FunctionType 2 /Domain [0 1] /C0 [{} {} {}] /C1 [{} {} {}] /N 1 >>",
                f(f64::from(c0.r) / 255.0),
                f(f64::from(c0.g) / 255.0),
                f(f64::from(c0.b) / 255.0),
                f(f64::from(c1.r) / 255.0),
                f(f64::from(c1.g) / 255.0),
                f(f64::from(c1.b) / 255.0)
            )
        })
        .collect();
    let function = if functions.len() == 1 {
        functions[0].clone()
    } else {
        let bounds = cleaned[1..cleaned.len() - 1]
            .iter()
            .map(|(position, _)| f(*position))
            .collect::<Vec<_>>()
            .join(" ");
        let encode = std::iter::repeat_n("0 1", functions.len())
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{}] /Bounds [{bounds}] /Encode [{encode}] >>",
            functions.join(" ")
        )
    };

    let extend = match shading.spread {
        // PDF shadings only clamp. Repeat/reflect are absent from the bundled
        // corpus (AxialShd/RadialShd default to pad); treat them as padded and
        // keep the rendered result stable rather than dropping the fill.
        ShadingSpread::Pad | ShadingSpread::Repeat | ShadingSpread::Reflect => [
            shading.extend_start || shading.spread != ShadingSpread::Pad,
            shading.extend_end || shading.spread != ShadingSpread::Pad,
        ],
    };
    let coords = match shading.kind {
        ShadingKind::Axial { start, end } => {
            format!("{} {} {} {}", f(start.0), f(start.1), f(end.0), f(end.1))
        }
        ShadingKind::Radial {
            start, end, radius, ..
        } => format!(
            "{} {} 0 {} {} {}",
            f(start.0),
            f(start.1),
            f(end.0),
            f(end.1),
            f(radius)
        ),
    };
    let kind = match shading.kind {
        ShadingKind::Axial { .. } => 2,
        ShadingKind::Radial { .. } => 3,
    };
    Some(format!(
        "<< /ShadingType {kind} /ColorSpace /DeviceRGB /Coords [{coords}] /Function {function} /Extend [{} {}] >>",
        if extend[0] { "true" } else { "false" },
        if extend[1] { "true" } else { "false" }
    ))
}

fn shading_key(shading: &Shading) -> String {
    let mut key = String::new();
    match shading.kind {
        ShadingKind::Axial { start, end } => {
            let _ = write!(
                key,
                "a:{}:{}:{}:{}",
                f(start.0),
                f(start.1),
                f(end.0),
                f(end.1)
            );
        }
        ShadingKind::Radial {
            start, end, radius, ..
        } => {
            let _ = write!(
                key,
                "r:{}:{}:{}:{}:{}",
                f(start.0),
                f(start.1),
                f(end.0),
                f(end.1),
                f(radius)
            );
        }
    }
    for (position, color) in shading.resolved_stops() {
        let _ = write!(
            key,
            ":{}:{:02x}{:02x}{:02x}{:02x}",
            f(position),
            color.r,
            color.g,
            color.b,
            color.a
        );
    }
    key
}

fn f(value: f64) -> String {
    if !value.is_finite() || value.abs() < 0.000_000_05 {
        return "0".to_string();
    }
    let mut text = format!("{value:.6}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" { "0".to_string() } else { text }
}

/// PDF resource dictionary for one page. Forms share it through an indirect
/// reference, which is why the object is reserved before content generation
/// and filled afterwards.
#[derive(Default)]
struct Resources {
    xobjects: Vec<(String, Ref)>,
    patterns: Vec<(String, Ref)>,
    extgstates: Vec<(String, Ref)>,
    xobject_keys: HashMap<String, String>,
    pattern_keys: HashMap<String, String>,
    extgstate_keys: HashMap<String, String>,
    next_xobject: usize,
    next_pattern: usize,
    next_extgstate: usize,
}

impl Resources {
    fn image(&mut self, key: &str, object: Ref) -> String {
        if let Some(name) = self.xobject_keys.get(key) {
            return name.clone();
        }
        self.next_xobject += 1;
        let name = format!("Im{}", self.next_xobject);
        self.xobject_keys.insert(key.to_string(), name.clone());
        self.xobjects.push((name.clone(), object));
        name
    }

    fn image_name(&self, key: &str) -> Option<String> {
        self.xobject_keys.get(key).cloned()
    }

    fn form(&mut self, object: Ref) -> String {
        self.next_xobject += 1;
        let name = format!("Fm{}", self.next_xobject);
        self.xobjects.push((name.clone(), object));
        name
    }

    fn pattern(&mut self, key: &str, object: Ref) -> String {
        if let Some(name) = self.pattern_keys.get(key) {
            return name.clone();
        }
        self.next_pattern += 1;
        let name = format!("P{}", self.next_pattern);
        self.pattern_keys.insert(key.to_string(), name.clone());
        self.patterns.push((name.clone(), object));
        name
    }

    fn pattern_name(&self, key: &str) -> Option<String> {
        self.pattern_keys.get(key).cloned()
    }

    fn extgstate(&mut self, pdf: &mut Pdf, alpha: u8, blend: Option<&str>) -> Result<String> {
        let blend = blend.unwrap_or("Normal");
        let key = format!("{alpha}:{blend}");
        if let Some(name) = self.extgstate_keys.get(&key) {
            return Ok(name.clone());
        }
        let mut dict = format!(
            "<< /Type /ExtGState /ca {} /CA {}",
            f(f64::from(alpha) / 255.0),
            f(f64::from(alpha) / 255.0)
        );
        if blend != "Normal" {
            let mode = pdf_blend(blend)
                .ok_or_else(|| OfdError::Render(format!("无法映射 PDF 混合模式：{blend}")))?;
            let _ = write!(dict, " /BM /{mode}");
        }
        dict.push_str(" >>");
        let object = pdf.add(dict);
        self.next_extgstate += 1;
        let name = format!("GS{}", self.next_extgstate);
        self.extgstate_keys.insert(key, name.clone());
        self.extgstates.push((name.clone(), object));
        Ok(name)
    }

    fn finish(&mut self, pdf: &mut Pdf, object: Ref) -> Result<()> {
        let mut dict = String::from("<<");
        if !self.xobjects.is_empty() {
            dict.push_str(" /XObject <<");
            for (name, reference) in &self.xobjects {
                let _ = write!(dict, " /{name} {}", reference.reference());
            }
            dict.push_str(" >>");
        }
        if !self.patterns.is_empty() {
            dict.push_str(" /Pattern <<");
            for (name, reference) in &self.patterns {
                let _ = write!(dict, " /{name} {}", reference.reference());
            }
            dict.push_str(" >>");
        }
        if !self.extgstates.is_empty() {
            dict.push_str(" /ExtGState <<");
            for (name, reference) in &self.extgstates {
                let _ = write!(dict, " /{name} {}", reference.reference());
            }
            dict.push_str(" >>");
        }
        dict.push_str(" >>");
        pdf.set(object, dict);
        Ok(())
    }
}

fn pdf_blend(blend: &str) -> Option<&'static str> {
    match blend {
        "darken" => Some("Darken"),
        "multiply" => Some("Multiply"),
        "screen" => Some("Screen"),
        "overlay" => Some("Overlay"),
        "lighten" => Some("Lighten"),
        _ => None,
    }
}

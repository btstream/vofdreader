//! End-to-end checks for the print-PDF entry point: object structure, mixed
//! page sizes, vector paths/gradients, outlines instead of fonts, images,
//! clipping, transparency groups and blend modes.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ofd_core::{OfdDocument, PageRenderer};
use zip::CompressionMethod;
use zip::write::{SimpleFileOptions, ZipWriter};

const OFD_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<OFD><DocBody><DocInfo><DocID>print</DocID><Title>print</Title></DocInfo><DocRoot>Doc_0/Document.xml</DocRoot></DocBody></OFD>"#;

const DOCUMENT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Document>
  <CommonData>
    <PublicRes>PublicRes.xml</PublicRes>
    <DocumentRes>DocumentRes.xml</DocumentRes>
    <PageArea><PhysicalBox>0 0 100 50</PhysicalBox></PageArea>
  </CommonData>
  <Pages>
    <Page ID="1" BaseLoc="Pages/Page1.xml"/>
    <Page ID="2" BaseLoc="Pages/Page2.xml"/>
    <Page ID="3" BaseLoc="Pages/Page3.xml"/>
  </Pages>
</Document>"#;

const PAGE1_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page>
  <Area><PhysicalBox>0 0 100 50</PhysicalBox></Area>
  <Content>
    <PathObject ID="3" Boundary="5 5 20 10" Fill="true" Stroke="true" LineWidth="0.5">
      <FillColor Value="219 241 245"/>
      <StrokeColor Value="0 0 0"/>
      <AbbreviatedData>M 0 0 L 20 0 L 20 10 C</AbbreviatedData>
    </PathObject>
    <PathObject ID="4" Boundary="30 25 20 10" Fill="true">
      <FillColor>
        <AxialShd StartPoint="0 0" EndPoint="20 0" Extend="3">
          <Segment Position="0"><Color Value="255 0 0"/></Segment>
          <Segment Position="1"><Color Value="0 0 255"/></Segment>
        </AxialShd>
      </FillColor>
      <AbbreviatedData>M 0 0 L 20 0 L 20 10 L 0 10 C</AbbreviatedData>
    </PathObject>
    <PathObject ID="7" Boundary="30 40 40 6" Fill="true">
      <FillColor>
        <AxialShd StartPoint="0 0" EndPoint="10 0" Extend="0" MapType="Reflect">
          <Segment Position="0"><Color Value="255 0 0"/></Segment>
          <Segment Position="1"><Color Value="0 0 255"/></Segment>
        </AxialShd>
      </FillColor>
      <AbbreviatedData>M 0 0 L 40 0 L 40 6 L 0 6 C</AbbreviatedData>
    </PathObject>
    <PathObject ID="8" Boundary="5 40 20 6" Fill="true">
      <FillColor>
        <AxialShd StartPoint="0 0" EndPoint="20 0" Extend="3">
          <Segment Position="0"><Color Value="0 160 0" Alpha="255"/></Segment>
          <Segment Position="1"><Color Value="0 160 0" Alpha="0"/></Segment>
        </AxialShd>
      </FillColor>
      <AbbreviatedData>M 0 0 L 20 0 L 20 6 L 0 6 C</AbbreviatedData>
    </PathObject>
    <PathObject ID="9" Boundary="70 5 20 20" Fill="true">
      <FillColor>
        <RadialShd StartPoint="10 10" EndPoint="10 10" EndRadius="10" Extend="3">
          <Segment Position="0"><Color Value="255 255 0"/></Segment>
          <Segment Position="1"><Color Value="0 0 0"/></Segment>
        </RadialShd>
      </FillColor>
      <AbbreviatedData>M 0 0 L 20 0 L 20 20 L 0 20 C</AbbreviatedData>
    </PathObject>
    <TextObject ID="5" Boundary="5 30 10 6" Font="1" Size="4">
      <CGTransform CodePosition="0" CodeCount="1" GlyphCount="1"><Glyphs>1</Glyphs></CGTransform>
      <TextCode X="0" Y="4">A</TextCode>
    </TextObject>
    <ImageObject ID="6" ResourceID="2 1" Boundary="60 30 10 10" BlendMode="Multiply"/>
  </Content>
</Page>"#;

const PAGE2_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page>
  <Area><PhysicalBox>0 0 50 100</PhysicalBox></Area>
  <Content>
    <CompositeObject ID="10" ResourceID="9 1" Boundary="5 5 40 40" Alpha="128"/>
    <PathObject ID="11" Boundary="5 50 20 20" Fill="true" Stroke="true">
      <FillColor Value="0 128 0"/>
      <AbbreviatedData>M 0 0 L 20 0 L 20 20 L 0 20 C</AbbreviatedData>
      <Clips TransFlag="false">
        <Clip><Area><Path Boundary="0 0 10 10">
          <AbbreviatedData>M 0 0 L 10 0 L 10 10 L 0 10 C</AbbreviatedData>
        </Path></Area></Clip>
      </Clips>
    </PathObject>
  </Content>
</Page>"#;

const PAGE3_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page>
  <Area><PhysicalBox>0 0 210 297</PhysicalBox></Area>
  <Content/>
</Page>"#;

const PUBLIC_RES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res>
  <Fonts>
    <Font ID="1" FontName="Audit" FamilyName="Audit">
      <FontFile>audit.ttf</FontFile>
    </Font>
  </Fonts>
</Res>"#;

const DOCUMENT_RES_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<Res BaseLoc="Res">
  <MultiMedias>
    <MultiMedia ID="2" Type="Image" Format="PNG">
      <MediaFile>image.png</MediaFile>
    </MultiMedia>
  </MultiMedias>
  <CompositeGraphicUnits>
    <CompositeGraphicUnit ID="9" Width="30" Height="30" BaseLoc="unit.xml"/>
    <CompositeGraphicUnit ID="10" Width="30" Height="30" BaseLoc="unit2.xml"/>
  </CompositeGraphicUnits>
</Res>"#;

const UNIT_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<CompositeGraphicUnit>
  <Content>
    <PathObject ID="20" Boundary="0 0 30 30" Fill="true">
      <FillColor Value="255 128 0"/>
      <AbbreviatedData>M 0 0 L 30 0 L 30 30 L 0 30 C</AbbreviatedData>
    </PathObject>
    <CompositeObject ID="21" ResourceID="10 1" Boundary="0 0 30 30" Alpha="128"/>
  </Content>
</CompositeGraphicUnit>"#;

const UNIT2_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<CompositeGraphicUnit>
  <Content>
    <PathObject ID="30" Boundary="0 0 20 20" Fill="true">
      <FillColor Value="0 64 192"/>
      <AbbreviatedData>M 0 0 L 20 0 L 20 20 L 0 20 C</AbbreviatedData>
    </PathObject>
  </Content>
</CompositeGraphicUnit>"#;

fn audit_font() -> Vec<u8> {
    STANDARD.decode("AAEAAAAKAIAAAwAgT1MvMkE4QXkAAAEoAAAAYGNtYXAADACUAAABkAAAADRnbHlmCHsoEQAAAcwAAAAWaGVhZFlVpJwAAACsAAAANmhoZWEFFgEuAAAA5AAAACRobXR4AfQAAAAAAYgAAAAGbG9jYQALAAAAAAHEAAAABm1heHAABAAFAAABCAAAACBuYW1lLh01yQAAAeQAAABacG9zdAAoAAAAAAJAAAAAJgABAAAAAQAA9LIRg18PPPUAAwPoAAAAAHwlsIAAAAAAfCWwgAAAAAAB9AK8AAAAAwACAAAAAAAAAAEAAAMg/zgAAAH0AAAAAAH0AAEAAAAAAAAAAAAAAAAAAAABAAEAAAACAAMAAQAAAAAAAgAAAAAAAAAAAAAAAAAAAAAAAwH0AZAABQAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAAAAAAAAAAAAAAAPz8/PwAAAEEAQQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAgAAAB9AAAAAAAAAAAAAIAAAADAAAAFAADAAEAAAAUAAQAIAAAAAQABAABAAAAQf//AAAAQf///8AAAQAAAAAAAAAAAAsAAAABAAAAAAH0ArwAAgAAMSEDAfT6ArwAAAAAAAQANgABAAAAAAABAAUAAAABAAAAAAACAAcABQADAAEECQABAAoADAADAAEECQACAA4AFkF1ZGl0UmVndWxhcgBBAHUAZABpAHQAUgBlAGcAdQBsAGEAcgAAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAgAAACQAAA==").unwrap()
}

fn write_entry(zip: &mut ZipWriter<std::fs::File>, name: &str, data: &[u8]) {
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    zip.start_file(name, options).unwrap();
    zip.write_all(data).unwrap();
}

fn print_document() -> (tempfile::TempDir, std::path::PathBuf) {
    let mut pixmap = resvg::tiny_skia::Pixmap::new(2, 2).unwrap();
    pixmap.fill(resvg::tiny_skia::Color::from_rgba8(200, 30, 30, 255));
    let png = pixmap.encode_png().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("print.ofd");
    let mut zip = ZipWriter::new(std::fs::File::create(&path).unwrap());
    for (name, data) in [
        ("OFD.xml", OFD_XML.as_bytes()),
        ("Doc_0/Document.xml", DOCUMENT_XML.as_bytes()),
        ("Doc_0/Pages/Page1.xml", PAGE1_XML.as_bytes()),
        ("Doc_0/Pages/Page2.xml", PAGE2_XML.as_bytes()),
        ("Doc_0/Pages/Page3.xml", PAGE3_XML.as_bytes()),
        ("Doc_0/PublicRes.xml", PUBLIC_RES_XML.as_bytes()),
        ("Doc_0/DocumentRes.xml", DOCUMENT_RES_XML.as_bytes()),
        ("Doc_0/Res/unit.xml", UNIT_XML.as_bytes()),
        ("Doc_0/Res/unit2.xml", UNIT2_XML.as_bytes()),
        ("Doc_0/Res/image.png", &png),
        ("Doc_0/audit.ttf", &audit_font()),
    ] {
        write_entry(&mut zip, name, data);
    }
    zip.finish().unwrap();
    (dir, path)
}

struct PdfFile {
    objects: Vec<Vec<u8>>,
}

impl PdfFile {
    fn parse(bytes: &[u8]) -> Self {
        let marker = b"startxref\n";
        let at = bytes
            .windows(marker.len())
            .rposition(|window| window == marker)
            .expect("startxref");
        let at = at + marker.len();
        let end = bytes[at..].iter().position(|byte| *byte == b'\n').unwrap();
        let xref: usize = std::str::from_utf8(&bytes[at..at + end])
            .unwrap()
            .parse()
            .unwrap();
        let tail = &bytes[xref..];
        assert!(tail.starts_with(b"xref\n0 "), "missing classic xref");
        let mut lines = tail.split(|byte| *byte == b'\n');
        assert_eq!(lines.next(), Some(&b"xref"[..]));
        let head = std::str::from_utf8(lines.next().unwrap()).unwrap();
        let size: usize = head[2..].parse().unwrap();
        let mut offsets = vec![0usize; size];
        let _free = lines.next().expect("free entry");
        for (index, slot) in offsets.iter_mut().enumerate().skip(1) {
            let line = std::str::from_utf8(lines.next().unwrap()).unwrap();
            *slot = line[..10].parse().unwrap();
            assert!(line.ends_with(" n "), "{line}");
            assert!(index < size);
        }
        let mut objects = vec![Vec::new(); size];
        for number in 1..size {
            let start = offsets[number];
            let end = if number + 1 < size {
                offsets[number + 1]
            } else {
                xref
            };
            let slice = &bytes[start..end];
            let header = format!("{number} 0 obj\n");
            assert!(slice.starts_with(header.as_bytes()), "object {number}");
            let endobj = slice
                .windows(6)
                .rposition(|window| window == b"endobj")
                .unwrap();
            objects[number] = slice[header.len()..endobj].to_vec();
        }
        Self { objects }
    }

    fn object(&self, number: usize) -> &[u8] {
        &self.objects[number]
    }

    fn page_numbers(&self) -> Vec<usize> {
        (1..self.objects.len())
            .filter(|number| {
                let body = self.object(*number);
                contains(body, b"/Type /Page ") && !contains(body, b"/Type /Pages")
            })
            .collect()
    }

    fn references(&self, body: &[u8], key: &str) -> Vec<usize> {
        let mut out = Vec::new();
        let needle = key.as_bytes();
        let mut from = 0;
        while let Some(at) = find(&body[from..], needle) {
            let start = from + at + needle.len();
            let rest = &body[start..];
            let end = rest
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap_or(rest.len());
            out.push(std::str::from_utf8(&rest[..end]).unwrap().parse().unwrap());
            from = start + end;
        }
        out
    }

    fn media_box(&self, page: usize) -> [f64; 4] {
        let body = std::str::from_utf8(self.object(page)).unwrap();
        let start = body.find("/MediaBox [").unwrap() + "/MediaBox [".len();
        let end = start + body[start..].find(']').unwrap();
        let values: Vec<f64> = body[start..end]
            .split_whitespace()
            .map(|value| value.parse().unwrap())
            .collect();
        [values[0], values[1], values[2], values[3]]
    }

    fn stream(&self, number: usize) -> Vec<u8> {
        use flate2::read::ZlibDecoder;
        use std::io::Read as _;
        let body = self.object(number);
        let stream = find(body, b"stream\n").expect("stream") + b"stream\n".len();
        let length_at = find(body, b"/Length ").unwrap() + b"/Length ".len();
        let length_end = length_at
            + body[length_at..]
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .unwrap();
        let length: usize = std::str::from_utf8(&body[length_at..length_end])
            .unwrap()
            .parse()
            .unwrap();
        let mut out = Vec::new();
        ZlibDecoder::new(&body[stream..stream + length])
            .read_to_end(&mut out)
            .unwrap();
        out
    }

    fn page_content(&self, page: usize) -> String {
        let contents = self.references(self.object(page), "/Contents ");
        assert_eq!(contents.len(), 1, "one content stream per page");
        String::from_utf8(self.stream(contents[0])).unwrap()
    }

    fn resources(&self, page: usize) -> usize {
        let body = self.object(page);
        self.references(body, "/Resources ")[0]
    }

    /// Direct `/XObject` entries in a resource dictionary (names → object).
    fn xobject_refs(&self, resources: usize) -> Vec<usize> {
        let body = String::from_utf8_lossy(self.object(resources)).to_string();
        let Some(start) = body.find("/XObject <<") else {
            return Vec::new();
        };
        let start = start + "/XObject <<".len();
        let Some(length) = body[start..].find(">>") else {
            return Vec::new();
        };
        let mut tokens = body[start..start + length].split_whitespace();
        let mut refs = Vec::new();
        while let Some(name) = tokens.next() {
            if !name.starts_with('/') {
                continue;
            }
            let (Some(number), Some(generation), Some(operator)) =
                (tokens.next(), tokens.next(), tokens.next())
            else {
                break;
            };
            if generation == "0" && operator == "R" {
                refs.push(number.parse().unwrap());
            }
        }
        refs
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    find(haystack, needle).is_some()
}

#[test]
fn print_pdf_has_mixed_page_sizes_and_vector_scene() {
    let (_dir, path) = print_document();
    let doc = OfdDocument::open(&path).unwrap();
    let renderer = PageRenderer::new(&doc);
    let pdf = renderer.render_print_pdf(&doc).unwrap();
    assert_eq!(
        pdf,
        renderer.render_print_pdf(&doc).unwrap(),
        "print PDF output must be deterministic"
    );
    assert!(pdf.starts_with(b"%PDF-1.7\n"));
    assert!(pdf.ends_with(b"%%EOF\n"));

    let parsed = PdfFile::parse(&pdf);
    let pages = parsed.page_numbers();
    assert_eq!(pages.len(), 3, "{pages:?}");
    let mm = |value: f64| value * 72.0 / 25.4;
    for (page, (width, height)) in pages
        .iter()
        .zip([(100.0, 50.0), (50.0, 100.0), (210.0, 297.0)])
    {
        let media = parsed.media_box(*page);
        assert!((media[0]).abs() < 1e-6);
        assert!((media[1]).abs() < 1e-6);
        assert!((media[2] - mm(width)).abs() < 0.01, "{media:?}");
        assert!((media[3] - mm(height)).abs() < 0.01, "{media:?}");
    }

    // Page 1: path fill+stroke, axial shading, glyph outlines, image + blend.
    let content = parsed.page_content(pages[0]);
    for operator in [" m\n", " l\n", "f\n", "S\n", "/Pattern cs", " Do"] {
        assert!(
            content.contains(operator),
            "missing {operator:?}\n{content}"
        );
    }
    assert!(
        !content.contains("Tj") && !content.contains("TJ"),
        "text must be outlines, not a font text run"
    );
    assert!(
        content.contains("/Pattern cs /P1 scn") && content.contains("/Pattern cs /P2 scn"),
        "axial and radial shading patterns: {content}"
    );
    assert!(
        content.matches(" l\n").count() > 4,
        "glyph outlines: {content}"
    );
    let resources = parsed.object(parsed.resources(pages[0]));
    assert!(
        contains(resources, b"/Pattern <<"),
        "gradient pattern resource"
    );
    assert!(
        contains(resources, b"/ExtGState <<"),
        "graphics state resource"
    );
    assert!(
        parsed
            .objects
            .iter()
            .any(|body| contains(body, b"/BM /Multiply")),
        "blend mode resource"
    );
    assert!(contains(resources, b"/XObject <<"));
    assert!(!contains(resources, b"/Font"), "no PDF font resources");
    assert!(
        !content.contains("/P3"),
        "repeat/alpha gradients must not become a clamped PDF shading"
    );

    // Image XObject and form XObject exist and are valid streams.
    let mut images = 0;
    let mut forms = 0;
    for number in 1..parsed.objects.len() {
        let body = parsed.object(number);
        if contains(body, b"/Subtype /Image") {
            images += 1;
            let stream = parsed.stream(number);
            if contains(body, b"/Width 2 /Height 2") {
                let expected = if contains(body, b"/ColorSpace /DeviceGray") {
                    2 * 2
                } else {
                    2 * 2 * 3
                };
                assert_eq!(stream.len(), expected, "2x2 image pixel buffer");
            } else {
                assert!(!stream.is_empty(), "gradient fallback image payload");
            }
        }
        if contains(body, b"/Subtype /Form") {
            forms += 1;
            assert!(contains(body, b"/Group << /Type /Group /S /Transparency"));
        }
    }
    assert!(
        images >= 3,
        "raster image plus repeat/alpha gradient fallbacks, got {images}"
    );
    assert!(forms >= 1, "opacity group form");

    // Page 2: clip and transparency-group form.
    let content = parsed.page_content(pages[1]);
    assert!(
        content.contains("W n") || content.contains("W* n"),
        "{content}"
    );
    assert!(content.contains(" Do"), "{content}");
    let resources = parsed.object(parsed.resources(pages[1]));
    assert!(contains(resources, b"/ExtGState <<"));

    // Page 3 is empty but still a white, correctly sized page.
    let content = parsed.page_content(pages[2]);
    assert!(content.contains("re W n"));
    assert!(content.contains(" re f"));
}

#[test]
fn print_pdf_pages_preserve_order_and_duplicates() {
    let (_dir, path) = print_document();
    let doc = OfdDocument::open(&path).unwrap();
    let renderer = PageRenderer::new(&doc);

    let full = renderer.render_print_pdf(&doc).unwrap();
    let explicit = renderer.render_print_pdf_pages(&doc, &[0, 1, 2]).unwrap();
    assert_eq!(full, explicit, "full API must reuse the page-list path");

    // Sparse order and a repeated page: one output page per list entry.
    let pdf = renderer.render_print_pdf_pages(&doc, &[2, 0, 2]).unwrap();
    let parsed = PdfFile::parse(&pdf);
    let pages = parsed.page_numbers();
    assert_eq!(pages.len(), 3, "one output page per entry");
    let mm = |value: f64| value * 72.0 / 25.4;
    for (page, (width, height)) in pages
        .iter()
        .zip([(210.0, 297.0), (100.0, 50.0), (210.0, 297.0)])
    {
        let media = parsed.media_box(*page);
        assert!((media[2] - mm(width)).abs() < 0.01, "{media:?}");
        assert!((media[3] - mm(height)).abs() < 0.01, "{media:?}");
    }
    // The two occurrences of source page 2 are independent page objects but
    // render identical content.
    let first = parsed.page_content(pages[0]);
    let last = parsed.page_content(pages[2]);
    assert_eq!(first, last, "duplicate entry keeps the same page content");
    assert!(
        !first.contains(" Do"),
        "empty source page has no image/form"
    );

    let single = renderer.render_print_pdf_pages(&doc, &[1]).unwrap();
    let parsed = PdfFile::parse(&single);
    let pages = parsed.page_numbers();
    assert_eq!(pages.len(), 1);
    let media = parsed.media_box(pages[0]);
    assert!((media[2] - mm(50.0)).abs() < 0.01);
    assert!((media[3] - mm(100.0)).abs() < 0.01);

    assert!(renderer.render_print_pdf_pages(&doc, &[]).is_err());
    assert!(renderer.render_print_pdf_pages(&doc, &[0, 3]).is_err());
    assert!(
        renderer
            .render_print_pdf_pages(&doc, &[usize::MAX])
            .is_err()
    );
}

#[test]
fn print_pdf_nested_forms_have_isolated_acyclic_resources() {
    let (_dir, path) = print_document();
    let doc = OfdDocument::open(&path).unwrap();
    let renderer = PageRenderer::new(&doc);
    let pdf = renderer.render_print_pdf(&doc).unwrap();
    let parsed = PdfFile::parse(&pdf);
    let pages = parsed.page_numbers();
    let page_resources = parsed.resources(pages[1]);

    let mut forms = Vec::new();
    for number in 1..parsed.objects.len() {
        if !contains(parsed.object(number), b"/Subtype /Form") {
            continue;
        }
        let resources = parsed.references(parsed.object(number), "/Resources ")[0];
        assert_ne!(
            resources, page_resources,
            "form {number} must not reuse the page resource dictionary"
        );
        assert!(
            !contains(parsed.object(resources), format!("{number} 0 R").as_bytes()),
            "form {number} resource dictionary refers to itself"
        );
        forms.push((number, resources));
    }
    assert!(
        forms.len() >= 2,
        "expected outer and nested transparency forms, got {forms:?}"
    );

    let form_numbers: HashSet<usize> = forms.iter().map(|(number, _)| *number).collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    for (form, resources) in &forms {
        let nested: Vec<usize> = parsed
            .xobject_refs(*resources)
            .into_iter()
            .filter(|number| form_numbers.contains(number))
            .collect();
        assert!(!nested.contains(form), "form {form} references itself");
        children.insert(*form, nested);
    }
    assert!(
        children.values().any(|nested| !nested.is_empty()),
        "the outer form should reference the nested form as an XObject"
    );

    let roots: Vec<usize> = parsed
        .xobject_refs(page_resources)
        .into_iter()
        .filter(|number| form_numbers.contains(number))
        .collect();
    assert!(
        !roots.is_empty(),
        "page resources must reference the outer form"
    );

    fn visit(
        node: usize,
        children: &HashMap<usize, Vec<usize>>,
        visiting: &mut HashSet<usize>,
        done: &mut HashSet<usize>,
    ) {
        if done.contains(&node) {
            return;
        }
        assert!(
            visiting.insert(node),
            "form resource tree has a cycle at object {node}"
        );
        for child in children.get(&node).into_iter().flatten() {
            visit(*child, children, visiting, done);
        }
        visiting.remove(&node);
        done.insert(node);
    }

    let mut visiting = HashSet::new();
    let mut done = HashSet::new();
    for root in roots {
        visit(root, &children, &mut visiting, &mut done);
    }
    assert!(
        done.len() >= 2,
        "both the outer and nested form must be reachable"
    );
}

#[test]
fn print_pdf_returns_an_error_for_unreadable_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.ofd");
    let mut zip = ZipWriter::new(std::fs::File::create(&path).unwrap());
    write_entry(&mut zip, "OFD.xml", OFD_XML.as_bytes());
    let document = DOCUMENT_XML.replace(
        r#"<Page ID="1" BaseLoc="Pages/Page1.xml"/>"#,
        r#"<Page ID="1" BaseLoc="Pages/Missing.xml"/>"#,
    );
    write_entry(&mut zip, "Doc_0/Document.xml", document.as_bytes());
    write_entry(&mut zip, "Doc_0/Pages/Page2.xml", PAGE2_XML.as_bytes());
    write_entry(&mut zip, "Doc_0/Pages/Page3.xml", PAGE3_XML.as_bytes());
    write_entry(&mut zip, "Doc_0/PublicRes.xml", PUBLIC_RES_XML.as_bytes());
    write_entry(
        &mut zip,
        "Doc_0/DocumentRes.xml",
        DOCUMENT_RES_XML.as_bytes(),
    );
    write_entry(&mut zip, "Doc_0/Res/unit.xml", UNIT_XML.as_bytes());
    zip.finish().unwrap();

    let doc = OfdDocument::open(&path).unwrap();
    let renderer = PageRenderer::new(&doc);
    assert!(
        renderer.render_print_pdf(&doc).is_err(),
        "a missing page must not produce a silently partial PDF"
    );
}

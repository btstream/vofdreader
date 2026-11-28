//! Minimal PDF 1.7 object writer for print output.
//!
//! Only the features this crate emits are implemented: indirect objects,
//! Flate-compressed streams, a classic cross-reference table and a document
//! catalog/page tree. Keeping the writer here avoids a PDF dependency and
//! keeps the output deterministic (no timestamps or random ids).

use std::io::Write as _;

use crate::error::{OfdError, Result};

/// An indirect object number. Object 0 is the free-list head and is never
/// returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ref(pub(crate) u32);

impl Ref {
    pub(crate) fn reference(self) -> String {
        format!("{} 0 R", self.0)
    }
}

#[derive(Default)]
pub(crate) struct Pdf {
    /// Object bodies indexed by object number; slot 0 is unused.
    objects: Vec<Option<Vec<u8>>>,
}

impl Pdf {
    pub(crate) fn new() -> Self {
        Self {
            objects: vec![None],
        }
    }

    /// Reserve a number for an object that is filled in after its contents
    /// have been built (resources, for example).
    pub(crate) fn reserve(&mut self) -> Ref {
        self.objects.push(None);
        Ref((self.objects.len() - 1) as u32)
    }

    pub(crate) fn set(&mut self, object: Ref, body: impl Into<Vec<u8>>) {
        let slot = &mut self.objects[object.0 as usize];
        debug_assert!(slot.is_none(), "object {} was already written", object.0);
        *slot = Some(body.into());
    }

    pub(crate) fn add(&mut self, body: impl Into<Vec<u8>>) -> Ref {
        let object = self.reserve();
        self.set(object, body);
        object
    }

    /// Adds a stream object. `dict` contains the dictionary entries without
    /// the enclosing `<<` `>>`; `/Length` and `/Filter` are appended here.
    pub(crate) fn add_stream(&mut self, dict: &str, data: &[u8]) -> Result<Ref> {
        let compressed = deflate(data)?;
        let mut body = Vec::with_capacity(compressed.len() + dict.len() + 96);
        body.extend_from_slice(b"<< ");
        body.extend_from_slice(dict.as_bytes());
        body.extend_from_slice(
            format!(
                " /Length {} /Filter /FlateDecode >>\nstream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        body.extend_from_slice(&compressed);
        body.extend_from_slice(b"\nendstream");
        Ok(self.add(body))
    }

    /// Serializes the file. `root` must be the catalog. Objects are consumed
    /// one at a time so their buffers are released as soon as they are copied
    /// into the output, instead of retaining every page body until the end.
    pub(crate) fn finish(self, root: Ref, info: Option<Ref>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");

        let size = self.objects.len();
        let mut offsets = vec![0usize; size];
        for (number, body) in self.objects.into_iter().enumerate().skip(1) {
            let body = body.ok_or_else(|| OfdError::Render(format!("PDF 对象 {number} 未写入")))?;
            offsets[number] = out.len();
            out.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
            out.extend_from_slice(&body);
            out.extend_from_slice(b"\nendobj\n");
        }

        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets.iter().skip(1) {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!("trailer\n<< /Size {size} /Root {} ", root.reference()).as_bytes(),
        );
        if let Some(info) = info {
            out.extend_from_slice(format!("/Info {} ", info.reference()).as_bytes());
        }
        out.extend_from_slice(format!(">>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        Ok(out)
    }
}

fn deflate(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
        bytes
            .windows(needle.len())
            .position(|window| window == needle)
    }

    #[test]
    fn xref_offsets_point_at_object_headers() {
        let mut pdf = Pdf::new();
        let root = pdf.reserve();
        let content = pdf.add_stream("/Type /Test", b"hello").unwrap();
        pdf.set(root, format!("<< /Contents {} >>", content.reference()));
        let bytes = pdf.finish(root, None).unwrap();

        let marker = b"startxref\n";
        let start = find(&bytes, marker).unwrap() + marker.len();
        let end = start
            + bytes[start..]
                .iter()
                .position(|byte| *byte == b'\n')
                .unwrap();
        let xref: usize = std::str::from_utf8(&bytes[start..end])
            .unwrap()
            .parse()
            .unwrap();
        assert!(bytes[xref..].starts_with(b"xref\n0 "));

        let mut lines = bytes[xref..].split(|byte| *byte == b'\n');
        assert_eq!(lines.next(), Some(&b"xref"[..]));
        let _size = lines.next().unwrap();
        let _free = lines.next().unwrap();
        let mut number = 1;
        for line in lines {
            let line = std::str::from_utf8(line).unwrap();
            if !line.ends_with(" n ") {
                continue;
            }
            let offset: usize = line[..10].parse().unwrap();
            let header = format!("{number} 0 obj\n");
            assert!(
                bytes[offset..].starts_with(header.as_bytes()),
                "missing object {number} at xref offset {offset}"
            );
            number += 1;
        }
        assert!(bytes.starts_with(b"%PDF-1.7\n"));
        assert!(bytes.ends_with(b"%%EOF\n"));
    }
}

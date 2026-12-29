//! Renders PDF pages to PNG with pdfium, loaded at runtime from the bundled library.
//!
//! Pages are scaled to a fixed long edge in pixels, never by DPI: vector exports from writing
//! tablets have huge page sizes, and the models gain nothing above about 2048 px.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use image::RgbImage;
use pdfium_render::prelude::*;
use sha2::{Digest, Sha256};

use crate::models::hex;
use crate::source::{encode_png, target_size};

/// The long edge at which pages are compared. The same whatever size the model gets, so that pages
/// are still recognised after switching models.
const COMPARE_PX: u32 = 2048;

#[derive(Debug, thiserror::Error)]
pub enum PdfError {
    #[error("could not load the pdfium library from {path}: {source}")]
    Library { path: PathBuf, source: PdfiumError },
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not a readable PDF: {source}")]
    Open { path: PathBuf, source: PdfiumError },
    #[error("page index {index} is out of range: the document has {count} pages")]
    PageOutOfRange { index: usize, count: usize },
    #[error("long edge must be at least 1 px")]
    InvalidSize,
    #[error("could not render page index {index}: {source}")]
    Render { index: usize, source: PdfiumError },
    #[error("could not encode PNG: {0}")]
    Encode(#[from] image::ImageError),
}

/// pdfium can be bound only once per process, so every `Renderer` shares this instance.
static PDFIUM: OnceLock<Pdfium> = OnceLock::new();
static BIND: Mutex<()> = Mutex::new(());

fn pdfium(lib_dir: &Path) -> Result<&'static Pdfium, PdfError> {
    if let Some(pdfium) = PDFIUM.get() {
        return Ok(pdfium);
    }
    let _guard = BIND.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pdfium) = PDFIUM.get() {
        return Ok(pdfium);
    }
    let path = Pdfium::pdfium_platform_library_name_at_path(lib_dir);
    let bindings =
        Pdfium::bind_to_library(&path).map_err(|source| PdfError::Library { path, source })?;
    Ok(PDFIUM.get_or_init(|| Pdfium::new(bindings)))
}

pub struct Renderer {
    pdfium: &'static Pdfium,
}

impl Renderer {
    /// Binds to the pdfium library in `lib_dir`. The first successful call in a process
    /// wins; later calls reuse that library whatever folder they name.
    pub fn new(lib_dir: impl AsRef<Path>) -> Result<Self, PdfError> {
        Ok(Self {
            pdfium: pdfium(lib_dir.as_ref())?,
        })
    }

    pub fn page_count(&self, path: impl AsRef<Path>) -> Result<usize, PdfError> {
        let doc = self.open(path.as_ref())?;
        Ok(page_total(&doc))
    }

    /// Renders the page at zero-based `index` to PNG bytes, scaled so that its long edge is
    /// exactly `long_edge_px` pixels.
    pub fn render(
        &self,
        path: impl AsRef<Path>,
        index: usize,
        long_edge_px: u32,
    ) -> Result<Vec<u8>, PdfError> {
        if long_edge_px == 0 || i32::try_from(long_edge_px).is_err() {
            return Err(PdfError::InvalidSize);
        }
        let doc = self.open(path.as_ref())?;
        let count = page_total(&doc);
        if index >= count {
            return Err(PdfError::PageOutOfRange { index, count });
        }
        Ok(encode_png(&draw(&doc, index, long_edge_px)?)?)
    }

    /// A fingerprint of each page, or `None` where the page can't be rendered. Pages with the same
    /// one look the same.
    pub fn fingerprints(&self, path: impl AsRef<Path>) -> Result<Vec<Option<String>>, PdfError> {
        let doc = self.open(path.as_ref())?;
        let fingerprint = |index| {
            let image = draw(&doc, index, COMPARE_PX).ok()?;
            let mut hash = Sha256::new_with_prefix("pdf 1");
            hash.update(image.width().to_le_bytes());
            hash.update(image.height().to_le_bytes());
            hash.update(image.as_raw());
            Some(hex(&hash.finalize()))
        };
        Ok((0..page_total(&doc)).map(fingerprint).collect())
    }

    /// Whether the page at zero-based `index` is a single colour. Ruled lines count as content,
    /// because they can't be told from writing.
    pub fn is_blank(&self, path: impl AsRef<Path>, index: usize) -> Result<bool, PdfError> {
        let doc = self.open(path.as_ref())?;
        let count = page_total(&doc);
        if index >= count {
            return Err(PdfError::PageOutOfRange { index, count });
        }
        let image = draw(&doc, index, COMPARE_PX)?;
        let first = image.get_pixel(0, 0);
        Ok(image.pixels().all(|pixel| pixel == first))
    }

    fn open(&self, path: &Path) -> Result<PdfDocument<'static>, PdfError> {
        let file = File::open(path).map_err(|source| PdfError::Read {
            path: path.to_owned(),
            source,
        })?;
        self.pdfium
            .load_pdf_from_reader(file, None)
            .map_err(|source| PdfError::Open {
                path: path.to_owned(),
                source,
            })
    }
}

/// Renders the page at `index`, which must be in range.
fn draw(doc: &PdfDocument, index: usize, long_edge_px: u32) -> Result<RgbImage, PdfError> {
    // The page count is a PdfPageIndex, so the cast is lossless.
    let page = doc
        .pages()
        .get(index as PdfPageIndex)
        .map_err(|source| PdfError::Render { index, source })?;
    let (width, height) = target_size(page.width().value, page.height().value, long_edge_px);
    let config = PdfRenderConfig::new().set_target_size(width as i32, height as i32);
    Ok(page
        .render_with_config(&config)
        .and_then(|bitmap| bitmap.as_image())
        .map_err(|source| PdfError::Render { index, source })?
        .into_rgb8())
}

fn page_total(doc: &PdfDocument) -> usize {
    usize::try_from(doc.pages().len()).unwrap_or(0)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::ImageFormat;

    fn resources() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("resources")
    }

    fn renderer() -> Renderer {
        Renderer::new(resources().join("pdfium")).expect("run scripts/fetch-deps.sh first")
    }

    fn sample() -> PathBuf {
        resources().join("sample.pdf")
    }

    /// A PDF with a page for each byte of `pages`. Pages with the same one look the same, and 0 is
    /// a blank page.
    pub(crate) fn with_pages(pages: &str) -> Vec<u8> {
        let kids: String = (0..pages.len())
            .map(|i| format!("{} 0 R ", 3 + 2 * i))
            .collect();
        let mut objects = vec![
            "<</Type/Catalog/Pages 2 0 R>>".to_owned(),
            format!("<</Type/Pages/Count {}/Kids[{kids}]>>", pages.len()),
        ];
        for (i, page) in pages.bytes().enumerate() {
            let draw = match page {
                0 => String::new(),
                width => format!("20 20 {width} 9 re f"),
            };
            objects.push(format!(
                "<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 400]/Contents {} 0 R>>",
                4 + 2 * i
            ));
            objects.push(format!(
                "<</Length {}>>stream\n{draw}\nendstream",
                draw.len()
            ));
        }
        let mut pdf = "%PDF-1.4\n".to_owned();
        let mut table = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (i, object) in objects.iter().enumerate() {
            table += &format!("{:010} 00000 n \n", pdf.len());
            pdf += &format!("{} 0 obj\n{object}\nendobj\n", i + 1);
        }
        let (start, size) = (pdf.len(), objects.len() + 1);
        pdf += &format!("{table}trailer<</Size {size}/Root 1 0 R>>\nstartxref\n{start}\n%%EOF");
        pdf.into_bytes()
    }

    fn png_size(png: &[u8]) -> (u32, u32) {
        let image = image::load_from_memory_with_format(png, ImageFormat::Png).unwrap();
        (image.width(), image.height())
    }

    #[test]
    fn counts_sample_pages() {
        assert_eq!(renderer().page_count(sample()).unwrap(), 2);
    }

    #[test]
    fn renders_long_edge_at_requested_size() {
        // The sample is A5 portrait: 420 × 595 pt.
        for (long_edge, width) in [(1024, 723), (2048, 1446)] {
            for index in 0..2 {
                let png = renderer().render(sample(), index, long_edge).unwrap();
                assert_eq!(png_size(&png), (width, long_edge));
            }
        }
    }

    #[test]
    fn fingerprints_tell_pages_apart() {
        let found = renderer().fingerprints(sample()).unwrap();
        assert_eq!(found, renderer().fingerprints(sample()).unwrap());
        assert_eq!(found.len(), 2);
        assert!(found[0].is_some() && found[1].is_some() && found[0] != found[1]);
    }

    #[test]
    fn pages_of_one_colour_are_blank() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Blank.pdf");
        std::fs::write(&path, with_pages("a\0")).unwrap();
        assert!(!renderer().is_blank(&path, 0).unwrap());
        assert!(renderer().is_blank(&path, 1).unwrap());
        assert!(!renderer().is_blank(sample(), 0).unwrap());
    }

    #[test]
    fn missing_file_is_a_read_error() {
        let err = renderer()
            .render(resources().join("missing.pdf"), 0, 1024)
            .unwrap_err();
        assert!(matches!(err, PdfError::Read { .. }), "{err}");
    }

    #[test]
    fn corrupt_file_is_an_open_error() {
        let path = std::env::temp_dir().join(format!("corrupt-{}.pdf", std::process::id()));
        std::fs::write(&path, b"%PDF-1.4 this is not a pdf").unwrap();
        let err = renderer().page_count(&path).unwrap_err();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(err, PdfError::Open { .. }), "{err}");
    }

    #[test]
    fn page_out_of_range_is_an_error() {
        let err = renderer().render(sample(), 2, 1024).unwrap_err();
        assert!(
            matches!(err, PdfError::PageOutOfRange { index: 2, count: 2 }),
            "{err}"
        );
    }

    #[test]
    fn zero_long_edge_is_an_error() {
        let err = renderer().render(sample(), 0, 0).unwrap_err();
        assert!(matches!(err, PdfError::InvalidSize), "{err}");
    }
}

//! Renders PDF pages to PNG with pdfium, loaded at runtime from the bundled library.
//!
//! Pages are scaled to a fixed long edge in pixels, never by DPI: vector exports from writing
//! tablets have huge page sizes, and the models gain nothing above about 2048 px.

use std::fs::File;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use image::ImageFormat;
use pdfium_render::prelude::*;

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
        let long_edge = i32::try_from(long_edge_px)
            .ok()
            .filter(|&px| px > 0)
            .ok_or(PdfError::InvalidSize)?;
        let doc = self.open(path.as_ref())?;
        let count = page_total(&doc);
        if index >= count {
            return Err(PdfError::PageOutOfRange { index, count });
        }
        // index < count, and count came from a PdfPageIndex, so the cast is lossless
        let page = doc
            .pages()
            .get(index as PdfPageIndex)
            .map_err(|source| PdfError::Render { index, source })?;

        let (width, height) = target_size(page.width().value, page.height().value, long_edge);
        let config = PdfRenderConfig::new().set_target_size(width, height);
        let image = page
            .render_with_config(&config)
            .and_then(|bitmap| bitmap.as_image())
            .map_err(|source| PdfError::Render { index, source })?
            .into_rgb8();

        let mut png = Vec::new();
        image.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
        Ok(png)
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

fn page_total(doc: &PdfDocument) -> usize {
    usize::try_from(doc.pages().len()).unwrap_or(0)
}

/// Pixel size for a page of `width` × `height` points with its long edge at `long_edge` px.
fn target_size(width: f32, height: f32, long_edge: i32) -> (i32, i32) {
    let short = |a: f32, b: f32| ((a / b) * long_edge as f32).round().max(1.0) as i32;
    if width >= height {
        (long_edge, short(height, width))
    } else {
        (short(width, height), long_edge)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resources() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("resources")
    }

    fn renderer() -> Renderer {
        Renderer::new(resources().join("pdfium")).expect("run scripts/fetch-deps.sh first")
    }

    fn sample() -> PathBuf {
        resources().join("sample.pdf")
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

    #[test]
    fn target_size_keeps_aspect_ratio() {
        assert_eq!(target_size(420.0, 595.0, 2048), (1446, 2048));
        assert_eq!(target_size(595.0, 420.0, 2048), (2048, 1446));
        assert_eq!(target_size(100.0, 100.0, 1536), (1536, 1536));
        assert_eq!(target_size(1.0, 10_000.0, 1024), (1, 1024));
    }
}

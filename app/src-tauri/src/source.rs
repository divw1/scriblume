//! Turns the files the app accepts into page images. Each file type has its own reader; the rest
//! of the app only sees pages. To add a type: write its reader, and add it here and to the file
//! types in `api.ts`.

use std::io::Cursor;
use std::path::Path;

use image::{ImageFormat, RgbImage};

use crate::note::{self, NoteError};
use crate::pdf::{self, PdfError};

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error(transparent)]
    Pdf(#[from] PdfError),
    #[error(transparent)]
    Note(#[from] NoteError),
}

impl SourceError {
    /// The file's content can't be used, so trying again only helps once it changes.
    pub fn is_unreadable(&self) -> bool {
        matches!(
            self,
            Self::Pdf(PdfError::Open { .. })
                | Self::Note(NoteError::Unsupported(_) | NoteError::Damaged { .. })
        )
    }

    /// No page of the file can be rendered: it is unreadable, or can't be accessed.
    pub fn affects_all_pages(&self) -> bool {
        self.is_unreadable()
            || matches!(
                self,
                Self::Pdf(PdfError::Read { .. }) | Self::Note(NoteError::Read { .. })
            )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Pdf,
    Note,
}

impl FileType {
    /// Goes by the extension; the readers check the content.
    pub fn of(path: &Path) -> Option<Self> {
        let ext = path.extension()?;
        if ext.eq_ignore_ascii_case("pdf") {
            Some(Self::Pdf)
        } else if ext.eq_ignore_ascii_case("note") {
            Some(Self::Note)
        } else {
            None
        }
    }
}

pub struct Renderer {
    pdf: pdf::Renderer,
}

impl Renderer {
    /// Binds to the pdfium library in `lib_dir`.
    pub fn new(lib_dir: impl AsRef<Path>) -> Result<Self, SourceError> {
        Ok(Self {
            pdf: pdf::Renderer::new(lib_dir)?,
        })
    }

    pub fn page_count(&self, path: impl AsRef<Path>) -> Result<usize, SourceError> {
        let path = path.as_ref();
        Ok(match FileType::of(path) {
            Some(FileType::Note) => note::page_count(path)?,
            _ => self.pdf.page_count(path)?,
        })
    }

    /// Renders the page at zero-based `index` to PNG bytes, scaled so that its long edge is
    /// exactly `long_edge_px` pixels.
    pub fn render(
        &self,
        path: impl AsRef<Path>,
        index: usize,
        long_edge_px: u32,
    ) -> Result<Vec<u8>, SourceError> {
        let path = path.as_ref();
        Ok(match FileType::of(path) {
            Some(FileType::Note) => note::render(path, index, long_edge_px)?,
            _ => self.pdf.render(path, index, long_edge_px)?,
        })
    }

    /// Whether there is nothing to read on the page at zero-based `index`.
    pub fn is_blank(&self, path: impl AsRef<Path>, index: usize) -> Result<bool, SourceError> {
        let path = path.as_ref();
        Ok(match FileType::of(path) {
            Some(FileType::Note) => note::is_blank(path, index)?,
            _ => self.pdf.is_blank(path, index)?,
        })
    }

    /// A fingerprint of each page, or `None` where a page can't be read. Pages with the same one
    /// look the same. Only for comparing files of the same type.
    pub fn fingerprints(&self, path: impl AsRef<Path>) -> Result<Vec<Option<String>>, SourceError> {
        let path = path.as_ref();
        Ok(match FileType::of(path) {
            Some(FileType::Note) => note::fingerprints(path)?,
            _ => self.pdf.fingerprints(path)?,
        })
    }
}

/// Pixel size for a page of `width` × `height` in any unit, with its long edge at `long_edge` px.
pub(crate) fn target_size(width: f32, height: f32, long_edge: u32) -> (u32, u32) {
    let short = |a: f32, b: f32| ((a / b) * long_edge as f32).round().max(1.0) as u32;
    if width >= height {
        (long_edge, short(height, width))
    } else {
        (short(width, height), long_edge)
    }
}

pub(crate) fn encode_png(image: &RgbImage) -> Result<Vec<u8>, image::ImageError> {
    let mut png = Vec::new();
    image.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_keeps_aspect_ratio() {
        assert_eq!(target_size(420.0, 595.0, 2048), (1446, 2048));
        assert_eq!(target_size(595.0, 420.0, 2048), (2048, 1446));
        assert_eq!(target_size(100.0, 100.0, 1536), (1536, 1536));
        assert_eq!(target_size(1.0, 10_000.0, 1024), (1, 1024));
    }
}

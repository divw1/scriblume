//! Reads `.note` files, the format some writing tablets store handwritten notes in.
//!
//! The format has no official documentation, so only versions known to work are accepted.
//! Layout: `note`, then a signature with the version. The last four bytes are the address of the
//! footer, which lists the pages; a page lists its layers, and a layer has the address of its
//! bitmap. Addresses and lengths are little-endian `u32`s, and every block starts with its
//! length. Lists are written as `<KEY:VALUE>` pairs. An address of 0 means "none".
//!
//! Bitmaps are greyscale: PNG for the user's own page templates, run-length encoded otherwise.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use base64::Engine;
use image::{DynamicImage, GrayImage, ImageFormat, imageops};
use sha2::{Digest, Sha256};

use crate::models::hex;
use crate::source::{encode_png, target_size};

const SIGNATURE: &[u8] = b"SN_FILE_VER_";
const SIGNATURE_AT: usize = 4;
const VERSIONS: RangeInclusive<u32> = 20200001..=20260016;
/// From this version on, bitmaps hold plain grey values beside the colour codes.
const GREY_VALUES_SINCE: u32 = 20230015;

/// The page sizes in use, in portrait and from small to large.
const SIZES: [(u32, u32); 2] = [(1404, 1872), (1920, 2560)];
const MAX_PIXELS: usize = 1920 * 2560;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
/// The value of pixels that let the layer below show through.
const CLEAR: u8 = 0xff;
/// The longest run that one pair of bytes can stand for.
const LONGEST_RUN: usize = 0x4000;

#[derive(Debug, thiserror::Error)]
pub enum NoteError {
    #[error("could not read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} is not a supported .note file")]
    Unsupported(PathBuf),
    #[error("{path} is a damaged .note file: {source}")]
    Damaged { path: PathBuf, source: Damage },
    #[error("page index {index} is out of range: the note has {count} pages")]
    PageOutOfRange { index: usize, count: usize },
    #[error("long edge must be at least 1 px")]
    InvalidSize,
    #[error("could not read page index {index}: {source}")]
    Page { index: usize, source: Damage },
    #[error("could not encode PNG: {0}")]
    Encode(#[from] image::ImageError),
}

/// What is wrong with a file's content, or why it couldn't be read.
#[derive(Debug, thiserror::Error)]
pub enum Damage {
    #[error(transparent)]
    Read(std::io::Error),
    #[error("a block lies outside the file")]
    OutsideFile,
    #[error("it lists no pages")]
    NoPages,
    #[error("a layer has an unknown size")]
    Size,
    #[error("a page template can't be read: {0}")]
    Template(image::ImageError),
}

pub fn page_count(path: &Path) -> Result<usize, NoteError> {
    Ok(Note::open(path)?.pages.len())
}

/// Renders the page at zero-based `index` to PNG bytes, scaled so that its long edge is exactly
/// `long_edge_px` pixels.
pub fn render(path: &Path, index: usize, long_edge_px: u32) -> Result<Vec<u8>, NoteError> {
    if long_edge_px == 0 {
        return Err(NoteError::InvalidSize);
    }
    let note = Note::open(path)?;
    let address = note.address(index)?;
    let page = note.page(address).map_err(|source| match source {
        Damage::Read(source) => NoteError::Read {
            path: path.to_owned(),
            source,
        },
        source => NoteError::Page { index, source },
    })?;
    let (width, height) = target_size(page.width() as f32, page.height() as f32, long_edge_px);
    let scaled = imageops::resize(&page, width, height, imageops::FilterType::CatmullRom);
    Ok(encode_png(&DynamicImage::from(scaled).into_rgb8())?)
}

/// A fingerprint of each page, or `None` where the page can't be read. Pages with the same one look
/// the same.
pub fn fingerprints(path: &Path) -> Result<Vec<Option<String>>, NoteError> {
    let note = Note::open(path)?;
    let pages = note.pages.iter();
    Ok(pages.map(|&at| note.fingerprint(at).ok()).collect())
}

/// Whether nothing is written on the page at zero-based `index`. Its template doesn't count.
pub fn is_blank(path: &Path, index: usize) -> Result<bool, NoteError> {
    let note = Note::open(path)?;
    let address = note.address(index)?;
    note.is_blank(address)
        .map_err(|source| NoteError::Page { index, source })
}

type Tags = HashMap<String, String>;

/// An open file. Blocks are read when needed, because a year of notes can be around 1 GB.
struct Note {
    file: RefCell<File>,
    length: usize,
    version: u32,
    /// The address of each page.
    pages: Vec<usize>,
}

impl Note {
    fn open(path: &Path) -> Result<Self, NoteError> {
        let read_error = |source| NoteError::Read {
            path: path.to_owned(),
            source,
        };
        let file = File::open(path).map_err(read_error)?;
        let length = file.metadata().map_err(read_error)?.len();
        let mut note = Self {
            file: RefCell::new(file),
            length: usize::try_from(length).unwrap_or(usize::MAX),
            version: 0,
            pages: Vec::new(),
        };
        let start = match note.read(0, SIGNATURE_AT + SIGNATURE.len() + 8) {
            Err(Damage::Read(source)) => return Err(read_error(source)),
            start => start.unwrap_or_default(), // too short
        };
        note.version = version(&start)
            .filter(|version| VERSIONS.contains(version))
            .ok_or_else(|| NoteError::Unsupported(path.to_owned()))?;
        note.pages = note.find_pages().map_err(|source| match source {
            Damage::Read(source) => read_error(source),
            source => NoteError::Damaged {
                path: path.to_owned(),
                source,
            },
        })?;
        Ok(note)
    }

    /// The address of the page at zero-based `index`.
    fn address(&self, index: usize) -> Result<usize, NoteError> {
        let count = self.pages.len();
        let address = self.pages.get(index).copied();
        address.ok_or(NoteError::PageOutOfRange { index, count })
    }

    fn find_pages(&self) -> Result<Vec<usize>, Damage> {
        let end = self.length.saturating_sub(4);
        let footer = self.tags(self.number(end)?)?;
        let mut pages: Vec<(u32, usize)> = footer
            .iter()
            .filter_map(|(key, value)| {
                let number = key.strip_prefix("PAGE")?.parse().ok()?;
                Some((number, value.parse().ok()?))
            })
            .collect();
        if pages.is_empty() {
            return Err(Damage::NoPages);
        }
        pages.sort_unstable();
        Ok(pages.into_iter().map(|(_, address)| address).collect())
    }

    fn read(&self, at: usize, length: usize) -> Result<Vec<u8>, Damage> {
        // Checked first, so a damaged length can't ask for more memory than the file's size.
        if at.checked_add(length).is_none_or(|end| end > self.length) {
            return Err(Damage::OutsideFile);
        }
        let mut bytes = vec![0; length];
        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(at as u64))
            .and_then(|_| file.read_exact(&mut bytes))
            .map_err(|e| match e.kind() {
                ErrorKind::UnexpectedEof => Damage::OutsideFile, // cut short since it was opened
                _ => Damage::Read(e),
            })?;
        Ok(bytes)
    }

    fn number(&self, at: usize) -> Result<usize, Damage> {
        let bytes = self.read(at, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().expect("four bytes")) as usize)
    }

    fn block(&self, at: usize) -> Result<Vec<u8>, Damage> {
        self.read(at.saturating_add(4), self.number(at)?)
    }

    fn tags(&self, at: usize) -> Result<Tags, Damage> {
        Ok(parse_tags(&String::from_utf8_lossy(&self.block(at)?)))
    }

    /// The page's visible layers from the bottom up, and whether it is in landscape: all that its
    /// image is made from, with the version.
    fn layers(&self, at: usize) -> Result<(Vec<Layer>, bool), Damage> {
        let page = self.tags(at)?;
        let landscape = page
            .get("ORIENTATION")
            .is_some_and(|angle| angle == "1090" || angle == "1270");
        let hidden = hidden_layers(&page);
        let mut layers = Vec::new();
        for name in layers_from_bottom(&page) {
            let background = name == "BGLAYER";
            let blank = background && page.get("PAGESTYLE").is_some_and(|s| s == "style_white");
            if blank || hidden.iter().any(|h| h == name) {
                continue;
            }
            let Some(address) = address(&page, name) else {
                continue;
            };
            let Some(bitmap) = self::address(&self.tags(address)?, "LAYERBITMAP") else {
                continue;
            };
            layers.push(Layer {
                background,
                bitmap: self.block(bitmap)?,
            });
        }
        Ok((layers, landscape))
    }

    /// Covers what the page is drawn from, without drawing it. Change the first line when a change
    /// to the reader makes pages look different, so that they are read again.
    fn fingerprint(&self, at: usize) -> Result<String, Damage> {
        let (layers, landscape) = self.layers(at)?;
        let mut hash = Sha256::new_with_prefix("note 1");
        hash.update([
            u8::from(self.version < GREY_VALUES_SINCE),
            u8::from(landscape),
        ]);
        for layer in layers {
            hash.update([u8::from(layer.background)]);
            hash.update((layer.bitmap.len() as u64).to_le_bytes());
            hash.update(layer.bitmap);
        }
        Ok(hex(&hash.finalize()))
    }

    fn is_blank(&self, at: usize) -> Result<bool, Damage> {
        let (layers, _) = self.layers(at)?;
        let mut written = layers.iter().filter(|layer| !layer.background);
        Ok(written.all(|layer| {
            let runs = layer.bitmap.as_chunks::<2>().0;
            !layer.bitmap.starts_with(PNG_SIGNATURE)
                && runs.iter().all(|&[code, _]| self.shade(code) == CLEAR)
        }))
    }

    /// Draws the page's visible layers over each other on white, at the size they are stored in.
    fn page(&self, at: usize) -> Result<GrayImage, Damage> {
        let (layers, landscape) = self.layers(at)?;
        let mut image: Option<GrayImage> = None;
        let mut only_template = false;
        for Layer { background, bitmap } in layers {
            let layer = self.bitmap(&bitmap, landscape)?;
            if let Some(template) = &mut image
                && only_template
                && template.dimensions() != layer.dimensions()
            {
                let (width, height) = layer.dimensions();
                *template =
                    imageops::resize(template, width, height, imageops::FilterType::Triangle);
            }
            only_template = image.is_none() && background;
            match &mut image {
                None => image = Some(layer),
                Some(image) if image.dimensions() == layer.dimensions() => {
                    for (below, above) in image.iter_mut().zip(layer.iter()) {
                        if *above != CLEAR {
                            *below = *above;
                        }
                    }
                }
                Some(_) => return Err(Damage::Size),
            }
        }
        // `CLEAR` is also white, so what no layer covers needs no further work.
        Ok(image.unwrap_or_else(|| {
            let (width, height) = turned(SIZES[0], landscape);
            GrayImage::from_pixel(width, height, image::Luma([CLEAR]))
        }))
    }

    fn bitmap(&self, data: &[u8], landscape: bool) -> Result<GrayImage, Damage> {
        if data.starts_with(PNG_SIGNATURE) {
            return template(data);
        }
        let pixels = unpack(data, |code| self.shade(code))?;
        let size = SIZES
            .into_iter()
            .find(|(width, height)| (width * height) as usize == pixels.len())
            .ok_or(Damage::Size)?;
        let (width, height) = turned(size, landscape);
        GrayImage::from_raw(width, height, pixels).ok_or(Damage::Size)
    }

    /// The grey value for a colour code. The codes differ between tablet generations.
    fn shade(&self, code: u8) -> u8 {
        let old = self.version < GREY_VALUES_SINCE;
        match code {
            0x61 | 0x66 => 0x00,
            0x62 => CLEAR,
            0x65 => 0xfe,
            0x63 | 0x67 if old => 0x9d,
            0x64 | 0x68 if old => 0xc9,
            0x63 => 0x30,
            0x64 => 0x50,
            grey => grey,
        }
    }
}

struct Layer {
    background: bool,
    /// As stored in the file.
    bitmap: Vec<u8>,
}

fn version(bytes: &[u8]) -> Option<u32> {
    let digits = bytes
        .get(SIGNATURE_AT..)?
        .strip_prefix(SIGNATURE)?
        .get(..8)?;
    std::str::from_utf8(digits).ok()?.parse().ok()
}

fn parse_tags(text: &str) -> Tags {
    text.split('<')
        .filter_map(|tag| tag.split_once('>')?.0.split_once(':'))
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

fn address(tags: &Tags, key: &str) -> Option<usize> {
    tags.get(key)?.parse().ok().filter(|&address| address != 0)
}

/// The names of the page's layers, in the order to draw them. The file lists the top one first.
fn layers_from_bottom(page: &Tags) -> Vec<&str> {
    let listed = page
        .get("LAYERSEQ")
        .map_or("LAYER3,LAYER2,LAYER1,MAINLAYER,BGLAYER", String::as_str);
    listed.split(',').rev().collect()
}

/// The layers switched off on the tablet, which its PDF export leaves out too. If the list can't
/// be read, all layers are drawn: better too much text than too little.
fn hidden_layers(page: &Tags) -> Vec<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Layer {
        layer_id: i32,
        #[serde(default)]
        is_background_layer: bool,
        is_visible: bool,
    }

    let Some(info) = page.get("LAYERINFO") else {
        return Vec::new();
    };
    // JSON with `#` for `:`, which separates keys from values here. Some files have it in base64.
    let json = match base64::engine::general_purpose::STANDARD.decode(info) {
        Ok(json) => String::from_utf8_lossy(&json).into_owned(),
        Err(_) => info.replace('#', ":"),
    };
    let layers: Vec<Layer> = serde_json::from_str(&json).unwrap_or_default();
    layers
        .into_iter()
        .filter(|layer| !layer.is_visible)
        .map(|layer| match layer.layer_id {
            _ if layer.is_background_layer => "BGLAYER".to_owned(),
            0 => "MAINLAYER".to_owned(),
            id => format!("LAYER{id}"),
        })
        .collect()
}

fn turned((width, height): (u32, u32), landscape: bool) -> (u32, u32) {
    if landscape {
        (height, width)
    } else {
        (width, height)
    }
}

/// Unpacks a run-length encoded bitmap: pairs of a colour code and a length. A length with its
/// high bit set is the upper part of a longer run if the next pair has the same colour.
fn unpack(data: &[u8], shade: impl Fn(u8) -> u8) -> Result<Vec<u8>, Damage> {
    let mut pixels = Vec::with_capacity(MAX_PIXELS);
    let mut push = |code: u8, length: usize| {
        if pixels.len() + length > MAX_PIXELS {
            return Err(Damage::Size);
        }
        pixels.resize(pixels.len() + length, shade(code));
        Ok(())
    };
    let mut held: Option<(u8, usize)> = None;
    for &[code, length] in data.as_chunks().0 {
        let length = usize::from(length);
        if let Some((held_code, upper)) = held.take() {
            if held_code == code {
                push(code, upper + length + 1)?;
                continue;
            }
            push(held_code, upper)?;
        }
        match length {
            0xff => push(code, LONGEST_RUN)?,
            0x80.. => held = Some((code, ((length & 0x7f) + 1) << 7)),
            _ => push(code, length + 1)?,
        }
    }
    // The last run may be given longer than what is left of the page.
    if let Some((code, _)) = held {
        let left = SIZES
            .iter()
            .filter_map(|(width, height)| ((width * height) as usize).checked_sub(pixels.len()))
            .next()
            .filter(|&left| left <= LONGEST_RUN)
            .ok_or(Damage::Size)?;
        pixels.resize(pixels.len() + left, shade(code));
    }
    Ok(pixels)
}

/// Decodes a page template of the user's own, on white where it is transparent.
fn template(png: &[u8]) -> Result<GrayImage, Damage> {
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(png), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(Damage::Template)?
        .into_luma_alpha8();
    Ok(GrayImage::from_fn(image.width(), image.height(), |x, y| {
        let [grey, alpha] = image.get_pixel(x, y).0.map(u32::from);
        image::Luma([((grey * alpha + 255 * (255 - alpha)) / 255) as u8])
    }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds `.note` files in code. They only prove that the reader matches our own idea of the
    /// format: check changes to the reader with a real file too.
    struct Builder(Vec<u8>);

    impl Builder {
        fn new(version: u32) -> Self {
            Self(format!("noteSN_FILE_VER_{version}").into_bytes())
        }

        /// Adds a block and returns its address.
        fn block(&mut self, data: &[u8]) -> usize {
            let at = self.0.len();
            self.0.extend((data.len() as u32).to_le_bytes());
            self.0.extend(data);
            at
        }

        /// Adds a page with `tags` and, from the top down, `layers` with their bitmaps.
        fn page(&mut self, tags: &str, layers: &[(&str, &[u8])]) -> usize {
            let mut page = tags.to_owned();
            let names: Vec<_> = layers.iter().map(|(name, _)| *name).collect();
            page += &format!("<LAYERSEQ:{}>", names.join(","));
            for (name, bitmap) in layers {
                let bitmap = self.block(bitmap);
                let layer = self.block(format!("<LAYERBITMAP:{bitmap}>").as_bytes());
                page += &format!("<{name}:{layer}>");
            }
            self.block(page.as_bytes())
        }

        fn finish(mut self, pages: &[usize]) -> Vec<u8> {
            let list = pages.iter().enumerate();
            let footer: String = list
                .map(|(i, at)| format!("<PAGE{}:{at}>", i + 1))
                .collect();
            let footer = self.block(footer.as_bytes());
            self.0.extend((footer as u32).to_le_bytes());
            self.0
        }
    }

    /// Encodes runs of equal pixels.
    fn pack(runs: &[(u8, usize)]) -> Vec<u8> {
        let mut data = Vec::new();
        for &(code, mut length) in runs {
            while length >= LONGEST_RUN {
                data.extend([code, 0xff]);
                length -= LONGEST_RUN;
            }
            if length > 128 {
                let upper = (length - 1) >> 7;
                data.extend([code, 0x80 | (upper - 1) as u8]);
                length -= upper << 7;
            }
            if length > 0 {
                data.extend([code, (length - 1) as u8]);
            }
        }
        data
    }

    const INK: u8 = 0x61;
    const NONE: u8 = 0x62;
    const LARGE: usize = 1920 * 2560;
    const SMALL: usize = 1404 * 1872;

    /// A bitmap of `size` pixels whose upper half has colour `code`.
    fn upper_half(code: u8, size: usize) -> Vec<u8> {
        pack(&[(code, size / 2), (NONE, size / 2)])
    }

    /// A two-page note, with `text` added to make its content differ.
    pub(crate) fn sample(text: &str) -> Vec<u8> {
        let mut note = Builder::new(20260016);
        note.block(text.as_bytes());
        let first = note.page("", &[("MAINLAYER", &upper_half(INK, LARGE))]);
        let second = note.page("", &[]);
        note.finish(&[first, second])
    }

    /// A note with a page for each byte of `pages`. Pages with the same one look the same.
    pub(crate) fn with_pages(pages: &str) -> Vec<u8> {
        let mut note = Builder::new(20260016);
        let draw = |ink: u8| {
            pack(&[
                (INK, usize::from(ink) * 1000),
                (NONE, LARGE - usize::from(ink) * 1000),
            ])
        };
        let pages: Vec<usize> = pages
            .bytes()
            .map(|page| note.page("", &[("MAINLAYER", &draw(page))]))
            .collect();
        note.finish(&pages)
    }

    /// A note with one page, of an unknown size.
    pub(crate) fn undrawable() -> Vec<u8> {
        let mut note = Builder::new(20260016);
        let page = note.page("", &[("MAINLAYER", &pack(&[(INK, 1000)]))]);
        note.finish(&[page])
    }

    fn save(bytes: &[u8]) -> tempfile::NamedTempFile {
        let file = tempfile::Builder::new().suffix(".note").tempfile().unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        file
    }

    /// The first page of a note with one page.
    fn draw(version: u32, tags: &str, layers: &[(&str, &[u8])]) -> Result<GrayImage, NoteError> {
        let mut note = Builder::new(version);
        let page = note.page(tags, layers);
        let file = save(&note.finish(&[page]));
        let note = Note::open(file.path())?;
        note.page(note.pages[0])
            .map_err(|source| NoteError::Page { index: 0, source })
    }

    /// The grey values near the top and the bottom.
    fn ends(image: &GrayImage) -> (u8, u8) {
        (image[(5, 5)].0[0], image[(5, image.height() - 5)].0[0])
    }

    fn png(image: impl Into<DynamicImage>) -> Vec<u8> {
        let mut png = std::io::Cursor::new(Vec::new());
        image.into().write_to(&mut png, ImageFormat::Png).unwrap();
        png.into_inner()
    }

    #[test]
    fn renders_pages_at_the_requested_size() {
        let file = save(&sample(""));
        assert_eq!(page_count(file.path()).unwrap(), 2);
        for index in 0..2 {
            let page = render(file.path(), index, 1024).unwrap();
            let page = image::load_from_memory(&page).unwrap().into_luma8();
            assert_eq!(page.dimensions(), (768, 1024));
            assert_eq!(ends(&page), (if index == 0 { 0 } else { 255 }, 255));
        }
        assert!(matches!(
            render(file.path(), 2, 1024),
            Err(NoteError::PageOutOfRange { index: 2, count: 2 })
        ));
        assert!(matches!(
            render(file.path(), 0, 0),
            Err(NoteError::InvalidSize)
        ));
    }

    #[test]
    fn pages_are_listed_by_number() {
        let mut note = Builder::new(20230015);
        let list: String = (1..=11).rev().map(|n| format!("<PAGE{n}:{n}00>")).collect();
        let footer = note.block(list.as_bytes());
        note.0.extend((footer as u32).to_le_bytes());
        let pages = Note::open(save(&note.0).path()).unwrap().pages;
        assert_eq!(pages, (1..=11).map(|n| n * 100).collect::<Vec<_>>());
    }

    #[test]
    fn page_size_and_orientation_come_from_the_file() {
        for (size, portrait) in [(LARGE, (1920, 2560)), (SMALL, (1404, 1872))] {
            let bitmap = upper_half(INK, size);
            let layers = [("MAINLAYER", bitmap.as_slice())];
            let page = |tags| draw(20230015, tags, &layers).unwrap();
            assert_eq!(page("<ORIENTATION:1000>").dimensions(), portrait);
            let landscape = page("<ORIENTATION:1090>");
            assert_eq!(landscape.dimensions(), (portrait.1, portrait.0));
            assert_eq!(ends(&landscape), (0, 255));
        }
    }

    #[test]
    fn upper_layers_cover_lower_ones_and_hidden_ones_are_left_out() {
        let (top, all) = (upper_half(0x80, LARGE), pack(&[(INK, LARGE)]));
        let layers = [("LAYER1", top.as_slice()), ("MAINLAYER", all.as_slice())];
        let page = |tags: &str| ends(&draw(20230015, tags, &layers).unwrap());
        assert_eq!(page(""), (0x80, 0));

        let hidden = |id| {
            format!(
                r##"[{{"layerId"#{id},"name"#"A","isBackgroundLayer"#false,"isVisible"#false}}]"##
            )
        };
        assert_eq!(page(&format!("<LAYERINFO:{}>", hidden(1))), (0, 0));
        assert_eq!(page(&format!("<LAYERINFO:{}>", hidden(0))), (0x80, 255));
        let base64 = base64::engine::general_purpose::STANDARD.encode(hidden(1).replace('#', ":"));
        assert_eq!(page(&format!("<LAYERINFO:{base64}>")), (0, 0));
        assert_eq!(page("<LAYERINFO:unknown>"), (0x80, 0), "draws everything");
    }

    #[test]
    fn templates_are_drawn_on_white() {
        let template = image::RgbaImage::from_fn(1920, 2560, |_, y| {
            image::Rgba([0, 0, 0, if y < 100 { 255 } else { 0 }])
        });
        let layers: [(&str, &[u8]); 2] = [
            ("MAINLAYER", &pack(&[(NONE, LARGE)])),
            ("BGLAYER", &png(template)),
        ];
        assert_eq!(ends(&draw(20260016, "", &layers).unwrap()), (0, 255));

        // One made for another page size is scaled to the page.
        let small =
            GrayImage::from_fn(140, 187, |_, y| image::Luma([if y < 90 { 0 } else { 255 }]));
        let layers: [(&str, &[u8]); 2] = [
            ("MAINLAYER", &pack(&[(NONE, LARGE)])),
            ("BGLAYER", &png(small)),
        ];
        let page = draw(20260016, "", &layers).unwrap();
        assert_eq!(page.dimensions(), (1920, 2560));
        assert_eq!(ends(&page), (0, 255));

        // The built-in blank background is packed in a way of its own, and not needed.
        let blank: [(&str, &[u8]); 1] = [("BGLAYER", &[NONE, 0xff])];
        let page = draw(20260016, "<PAGESTYLE:style_white>", &blank).unwrap();
        assert_eq!(ends(&page), (255, 255));
    }

    #[test]
    fn pages_without_writing_are_blank() {
        let blank = |tags: &str, layers: &[(&str, &[u8])]| {
            let mut note = Builder::new(20260016);
            let page = note.page(tags, layers);
            is_blank(save(&note.finish(&[page])).path(), 0).unwrap()
        };
        let (ink, clear) = (upper_half(INK, LARGE), pack(&[(NONE, LARGE)]));
        let template = ("BGLAYER", &ink[..]);
        assert!(blank("", &[]));
        assert!(blank("", &[template]));
        assert!(blank("", &[("MAINLAYER", &clear), template]));
        assert!(!blank("", &[("MAINLAYER", &ink), template]));
        assert!(!blank("", &[("LAYER1", &ink), ("MAINLAYER", &clear)]));
        let dot = pack(&[(NONE, 5000), (INK, 1), (NONE, LARGE - 5001)]);
        assert!(!blank("", &[("MAINLAYER", &dot)]));
        let hidden = r##"<LAYERINFO:[{"layerId"#1,"isVisible"#false}]>"##;
        assert!(blank(hidden, &[("LAYER1", &ink), ("MAINLAYER", &clear)]));
    }

    #[test]
    fn fingerprints_follow_what_a_page_looks_like() {
        let of = |version, tags: &str, layers: &[(&str, &[u8])]| {
            let mut note = Builder::new(version);
            note.block(tags.as_bytes()); // moves the page within the file
            let page = note.page(tags, layers);
            let file = save(&note.finish(&[page]));
            fingerprints(file.path()).unwrap().remove(0).unwrap()
        };
        let (ink, grey) = (upper_half(INK, LARGE), upper_half(0x80, LARGE));
        let (a, b) = (("LAYER1", &ink[..]), ("MAINLAYER", &grey[..]));
        let page = of(20260016, "", &[a, b]);
        assert_eq!(page, of(20260016, "<PAGEID:other>", &[a, b]));
        assert_eq!(page, of(20230015, "", &[a, b]), "drawn the same");
        let hidden = r##"<LAYERINFO:[{"layerId"#1,"isVisible"#false}]>"##;
        let others = [
            of(20220013, "", &[a, b]),
            of(20260016, "<ORIENTATION:1090>", &[a, b]),
            of(20260016, "", &[b, a]),
            of(20260016, hidden, &[a, b]),
            of(20260016, "", &[a]),
            of(20260016, "", &[]),
            of(20260016, "", &[a, ("BGLAYER", &grey)]),
        ];
        for (i, other) in others.iter().enumerate() {
            assert_ne!(page, *other, "{i}");
            assert!(!others[..i].contains(other), "{i}");
        }
    }

    #[test]
    fn grey_codes_depend_on_the_version() {
        for (version, code, grey) in [
            (20220013, 0x63, 0x9d),
            (20220013, 0x64, 0xc9),
            (20230015, 0x63, 0x30),
            (20230015, 0x9d, 0x9d),
            (20230015, 0x66, 0x00),
        ] {
            let bitmap = upper_half(code, SMALL);
            let page = draw(version, "", &[("MAINLAYER", &bitmap)]).unwrap();
            assert_eq!(ends(&page), (grey, 255), "{version} {code:#x}");
        }
    }

    #[test]
    fn unpacks_runs_of_every_length() {
        let runs = [
            (1, 1),
            (2, 128),
            (3, 129),
            (4, 5000),
            (5, 16384),
            (6, 40000),
        ];
        let expected: Vec<u8> = runs
            .iter()
            .flat_map(|&(code, length)| std::iter::repeat_n(code, length))
            .collect();
        assert!(unpack(&pack(&runs), |code| code).unwrap() == expected);
        // Two colours in a row, both with only an upper part.
        assert_eq!(unpack(&[1, 0x80, 2, 0], |c| c).unwrap().len(), 129);
        // The last run is cut off at the end of the page.
        let mut cut = pack(&[(1, SMALL - 10)]);
        cut.extend([2, 0x80]);
        assert_eq!(unpack(&cut, |c| c).unwrap().len(), SMALL);
    }

    #[test]
    fn other_files_and_versions_are_not_supported() {
        for bytes in [
            &b""[..],
            b"another app's note",
            b"SN_FILE_ASA_20190529",
            b"noteSN_FILE_VER_2026",
            &Builder::new(20990001).finish(&[100]),
        ] {
            let error = page_count(save(bytes).path()).unwrap_err();
            assert!(matches!(error, NoteError::Unsupported(_)), "{error}");
        }
        let missing = page_count(Path::new("missing.note")).unwrap_err();
        assert!(matches!(missing, NoteError::Read { .. }), "{missing}");
    }

    #[test]
    fn damaged_files_give_errors() {
        let whole = sample("");
        for length in [24, 30, whole.len() / 2, whole.len() - 1] {
            let error = page_count(save(&whole[..length]).path()).unwrap_err();
            assert!(matches!(error, NoteError::Damaged { .. }), "{error}");
        }
        // One bad page leaves the others readable.
        let mut note = Builder::new(20260016);
        let good = note.page("", &[]);
        let pages = [
            note.page("", &[("MAINLAYER", &pack(&[(INK, 1000)]))]),
            note.page("", &[("MAINLAYER", &pack(&[(INK, LARGE + 1)]))]),
            note.page("", &[("BGLAYER", PNG_SIGNATURE)]),
            note.block(b"<LAYER1:4000000000>"),
            usize::MAX >> 32,
            good,
        ];
        let file = save(&note.finish(&pages));
        for index in 0..5 {
            let error = render(file.path(), index, 1024).unwrap_err();
            assert!(matches!(error, NoteError::Page { .. }), "{index}: {error}");
        }
        render(file.path(), 5, 1024).unwrap();
        let found = fingerprints(file.path()).unwrap();
        assert!(found[3].is_none() && found[4].is_none() && found[5].is_some());
    }
}

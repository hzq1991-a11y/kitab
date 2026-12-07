// SPDX-License-Identifier: AGPL-3.0-or-later

//! The document model shared by every format (PLAN.md §3.3).
//!
//! Plain data shared by the engine (`kitab-mupdf`), the store (`kitab-store`)
//! and the UI (`kitab-ui`): formats, page sizes, outline, permissions, render
//! requests, locators and reading state.

pub mod archive;
mod form;
mod image_render;
pub use image_render::{ImageDecodeQuality, ImageRenderSettings, ImageScaling};
mod legible;
mod markup;
mod model;
pub mod notes;
mod ranges;
mod signature;
pub mod spoken;
pub use form::*;
pub use legible::{legible, meaningful, placeholder};
pub use markup::*;
pub use model::*;
pub use ranges::parse_page_ranges;
pub use signature::*;

/// How text on an ink-on-paper page is darkened and widened when it is rasterised (D31).
///
/// PDF pages are often set in a *Light* CJK face (`ShanHeiSun-Light` in 戰國演義), and
/// vello does no hinting: at 13–21 device pixels per em a one-pixel stem lands between
/// pixel centres and comes out as two grey pixels, so pages read lighter than in readers
/// that hint or substitute a heavier face. These two numbers are the contrast curve the
/// renderers apply to the coverage — `gamma` darkens partial coverage, `gain` widens it.
///
/// The user picks them in Settings › Reading; the renderers read them through
/// [`text_contrast`], so both the GPU mask pass and the CPU fallback agree.
pub mod text_contrast {
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Coverage is raised to this power before it becomes ink: 1.0 = as drawn.
    pub const GAMMA_DEFAULT: f32 = 0.65;
    /// Coverage is multiplied by this after the gamma: 1.0 = as drawn, wider = thicker.
    pub const GAIN_DEFAULT: f32 = 1.35;

    static GAMMA: AtomicU32 = AtomicU32::new(GAMMA_DEFAULT.to_bits());
    static GAIN: AtomicU32 = AtomicU32::new(GAIN_DEFAULT.to_bits());

    /// The curve the renderers apply, as `(gamma, gain)`.
    pub fn text_contrast() -> (f32, f32) {
        (
            f32::from_bits(GAMMA.load(Ordering::Relaxed)),
            f32::from_bits(GAIN.load(Ordering::Relaxed)),
        )
    }

    /// Set the curve from the user's settings; the range is clamped so a bad value
    /// cannot turn a page black or invisible.
    pub fn set_text_contrast(gamma: f32, gain: f32) {
        let gamma = if gamma.is_finite() {
            gamma.clamp(0.3, 1.0)
        } else {
            GAMMA_DEFAULT
        };
        let gain = if gain.is_finite() {
            gain.clamp(1.0, 2.0)
        } else {
            GAIN_DEFAULT
        };
        GAMMA.store(gamma.to_bits(), Ordering::Relaxed);
        GAIN.store(gain.to_bits(), Ordering::Relaxed);
    }
}

/// A file format Kitab can open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Pdf,
    Xps,
    Epub,
    Mobi,
    Fb2,
    Cbz,
    /// A comic book in a RAR archive (`.cbr`).
    Cbr,
    /// A comic book in a 7z archive (`.cb7`).
    Cb7,
    /// A scanned book or document (`.djvu`, `.djv`).
    Djvu,
    Image,
    Txt,
    Markdown,
    /// AsciiDoc (`.adoc`, `.asciidoc`), read into the same flow as Markdown.
    AsciiDoc,
    /// A data or config file that opens straight into the editor: JSON,
    /// INI, `.env`, logs. Never taken for a book by a folder scan.
    Code,
}

/// How a format is laid out on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutKind {
    /// Pages with their own fixed size (PDF, comics, DjVu, fixed-layout EPUB).
    Fixed,
    /// Text reflowed into pages for the window size (EPUB, MOBI, FB2, TXT).
    Reflow,
    /// One continuous flow (Markdown, AsciiDoc).
    Flow,
}

impl Format {
    /// The layout a format uses by default. Fixed-layout EPUB is decided per
    /// document, not here.
    pub fn default_layout(self) -> LayoutKind {
        match self {
            Format::Pdf
            | Format::Xps
            | Format::Cbz
            | Format::Cbr
            | Format::Cb7
            | Format::Djvu
            | Format::Image => LayoutKind::Fixed,
            Format::Epub | Format::Mobi | Format::Fb2 | Format::Txt => LayoutKind::Reflow,
            Format::Markdown | Format::AsciiDoc | Format::Code => LayoutKind::Flow,
        }
    }

    /// Guess the format from a file extension (without the dot, any case).
    /// Content sniffing comes later; this is only a hint.
    pub fn from_extension(ext: &str) -> Option<Format> {
        let ext = ext.to_ascii_lowercase();
        Some(match ext.as_str() {
            "pdf" => Format::Pdf,
            "xps" | "oxps" => Format::Xps,
            "epub" => Format::Epub,
            "mobi" | "azw" | "azw3" => Format::Mobi,
            "fb2" => Format::Fb2,
            "cbz" => Format::Cbz,
            "cbr" => Format::Cbr,
            "cb7" => Format::Cb7,
            "djvu" | "djv" => Format::Djvu,
            // A plain archive of pictures reads as a comic when opened from
            // inside Kitab (GitHub #7). Kitab never claims these in the OS,
            // and folder scans take only a zip of pictures: see
            // [`Format::is_plain_archive`] and [`archive::zip_is_pictures`].
            "zip" => Format::Cbz,
            "rar" => Format::Cbr,
            "7z" => Format::Cb7,
            "png" | "jpg" | "jpeg" | "gif" | "bmp" | "tif" | "tiff" | "webp" => Format::Image,
            "txt" => Format::Txt,
            // MDX: Markdown with JSX, read as its Markdown.
            "md" | "markdown" | "mdown" | "mkd" | "mdx" => Format::Markdown,
            // Not "asc": that is far more often a PGP signature or key.
            "adoc" | "asciidoc" => Format::AsciiDoc,
            // `.env` files are mostly named just ".env": see kitab_md::code::Lang.
            "json" | "jsonc" | "json5" | "geojson" | "webmanifest" | "har" | "code-workspace"
            | "jsonl" | "ndjson" | "ini" | "cfg" | "conf" | "toml" | "properties" | "desktop"
            | "service" | "timer" | "socket" | "mount" | "inf" | "url" | "reg" | "env" | "log"
            | "gitignore" | "dockerignore" | "npmignore" | "csv" | "tsv" | "srt" | "vtt" => {
                Format::Code
            }
            _ => return None,
        })
    }

    /// Whether a folder scan, the library and "next book" count it as
    /// something to read (data and config files are opened, not collected).
    pub fn is_book(self) -> bool {
        !matches!(self, Format::Image | Format::Code)
    }

    /// A general archive (.zip, .rar, .7z) rather than a comic: it opens as
    /// one when asked to, but a folder scan takes it for a book only when it
    /// is a zip of pictures ([`archive::zip_is_pictures`]).
    pub fn is_plain_archive(ext: &str) -> bool {
        ["zip", "rar", "7z"]
            .iter()
            .any(|a| ext.eq_ignore_ascii_case(a))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_is_case_insensitive() {
        assert_eq!(Format::from_extension("PDF"), Some(Format::Pdf));
        assert_eq!(Format::from_extension("Md"), Some(Format::Markdown));
        assert_eq!(Format::from_extension("MDX"), Some(Format::Markdown));
        assert_eq!(Format::from_extension("docx"), None);
        assert_eq!(Format::from_extension("ADOC"), Some(Format::AsciiDoc));
        assert_eq!(Format::from_extension("asciidoc"), Some(Format::AsciiDoc));
        assert_eq!(Format::from_extension("asc"), None);
        assert_eq!(Format::from_extension("JSON"), Some(Format::Code));
        assert_eq!(Format::from_extension("log"), Some(Format::Code));
        assert_eq!(Format::from_extension("TOML"), Some(Format::Code));
        assert_eq!(Format::from_extension("code-workspace"), Some(Format::Code));
        assert_eq!(Format::from_extension("csv"), Some(Format::Code));
        assert!(!Format::Code.is_book());
        assert!(Format::Txt.is_book());
    }

    #[test]
    fn comics_and_djvu() {
        assert_eq!(Format::from_extension("CBR"), Some(Format::Cbr));
        assert_eq!(Format::from_extension("cb7"), Some(Format::Cb7));
        assert_eq!(Format::from_extension("djv"), Some(Format::Djvu));
        assert_eq!(Format::from_extension("djvu"), Some(Format::Djvu));
        // Plain archives open as comics, but are marked as archives.
        assert_eq!(Format::from_extension("ZIP"), Some(Format::Cbz));
        assert_eq!(Format::from_extension("rar"), Some(Format::Cbr));
        assert_eq!(Format::from_extension("7z"), Some(Format::Cb7));
        assert!(Format::is_plain_archive("Zip") && !Format::is_plain_archive("cbz"));
        for f in [Format::Cbr, Format::Cb7, Format::Djvu] {
            assert_eq!(f.default_layout(), LayoutKind::Fixed);
        }
    }

    #[test]
    fn layouts() {
        assert_eq!(Format::Pdf.default_layout(), LayoutKind::Fixed);
        assert_eq!(Format::Epub.default_layout(), LayoutKind::Reflow);
        assert_eq!(Format::Markdown.default_layout(), LayoutKind::Flow);
        assert_eq!(Format::AsciiDoc.default_layout(), LayoutKind::Flow);
    }
}

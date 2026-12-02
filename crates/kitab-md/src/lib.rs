// SPDX-License-Identifier: AGPL-3.0-or-later

//! Markdown for Kitab (PLAN.md §3.4): `text → normalise → frontmatter →
//! pulldown-cmark (GFM) → sanitise → block tree`. The UI draws the tree; no
//! HTML is ever run. The one HTML Kitab makes is for printing ([`print`]):
//! the escaped tree, laid out on paper by MuPDF, no scripts or links. Raw HTML passes through an allow-list
//! (`details`, `summary`, `kbd`, `sub`, `sup`, `br`, `img`, `a` and inline
//! formatting); everything else is dropped, and `<script>`, `<style>`,
//! `<iframe>`, `<svg>` and friends lose their content too (AGENTS.md rule 11).

mod adoc;
pub mod code;
mod front;
mod highlight;
mod html;
pub mod math;
pub mod mdx;
mod model;
mod parse;
pub mod print;
mod slug;

pub use highlight::highlight;
pub use model::*;
pub use slug::slugify;

/// The light markup languages Kitab reads into the same block tree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Syntax {
    #[default]
    Markdown,
    AsciiDoc,
    /// Markdown with JSX (`.mdx`): read as its Markdown ([`mdx`]).
    Mdx,
}

/// AsciiDoc's file extensions. Not `.asc`: that is far more often a PGP
/// signature or key than a document.
pub const ASCIIDOC_EXTENSIONS: &[&str] = &["adoc", "asciidoc"];

impl Syntax {
    /// The syntax a file is written in, by its extension (Markdown unless
    /// it's AsciiDoc's).
    pub fn from_path(path: &std::path::Path) -> Syntax {
        let adoc = path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            ASCIIDOC_EXTENSIONS
                .iter()
                .any(|a| e.eq_ignore_ascii_case(a))
        });
        let mdx = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mdx"));
        if adoc {
            Syntax::AsciiDoc
        } else if mdx {
            Syntax::Mdx
        } else {
            Syntax::Markdown
        }
    }

    /// Parse `source` as this syntax. Never fails.
    pub fn parse(self, source: &str) -> MdDoc {
        match self {
            Syntax::Markdown => parse(source),
            Syntax::AsciiDoc => parse_asciidoc(source),
            Syntax::Mdx => parse(&mdx::to_markdown(source)),
        }
    }
}

/// Parse an AsciiDoc document into the same tree as Markdown. Never fails:
/// anything odd becomes text. Covers the common Asciidoctor syntax; see
/// [`adoc`] for what is and isn't read.
pub fn parse_asciidoc(source: &str) -> MdDoc {
    adoc::parse(source)
}

/// Parse a Markdown document. Never fails: anything odd becomes text.
pub fn parse(source: &str) -> MdDoc {
    let text = normalise(source);
    let (front, body) = front::split(&text);
    let mut doc = parse::blocks(body);
    // Lines before the body (the frontmatter) count for the editor.
    let front_lines = text[..text.len() - body.len()].matches('\n').count();
    for l in &mut doc.block_lines {
        *l += front_lines;
    }
    match front {
        Some(front::Front::Valid(pairs)) => {
            doc.title = pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("title"))
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty());
            doc.author = pairs
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("author"))
                .map(|(_, v)| v.clone())
                .filter(|v| !v.is_empty());
            doc.blocks.insert(0, Block::Frontmatter(pairs));
            doc.block_lines.insert(0, 0);
            doc.aligns.insert(0, crate::Align::None);
            doc.shift_outline(1);
        }
        Some(front::Front::Invalid(raw)) => {
            doc.blocks.insert(
                0,
                Block::Code {
                    lang: "yaml".into(),
                    tokens: highlight::highlight("yaml", &raw),
                    text: raw,
                },
            );
            doc.block_lines.insert(0, 0);
            doc.aligns.insert(0, crate::Align::None);
            doc.shift_outline(1);
        }
        None => {}
    }
    if doc.title.is_none() {
        doc.title = doc
            .outline
            .iter()
            .find(|h| h.level == 1)
            .map(|h| h.text.clone());
    }
    doc
}

/// CRLF to LF, and Unicode bullets at the start of a line ("• item") to
/// Markdown list markers, except inside code fences (md-viewer-pwa's
/// `normalizeMarkdown`).
pub fn normalise(source: &str) -> String {
    let text = source
        .strip_prefix('\u{feff}')
        .unwrap_or(source)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<(char, usize)> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent = &line[..line.len() - trimmed.len()];
        let marker = trimmed.chars().next();
        let run = |c: char| trimmed.chars().take_while(|x| *x == c).count();
        if let Some(c @ ('`' | '~')) = marker {
            let n = run(c);
            if n >= 3 {
                match fence {
                    None => fence = Some((c, n)),
                    Some((fc, fnum)) if fc == c && n >= fnum && trimmed[n..].trim().is_empty() => {
                        fence = None
                    }
                    _ => {}
                }
                out.push_str(line);
                continue;
            }
        }
        if fence.is_none() {
            // md-viewer-pwa's set: bullets pasted from docs and social posts.
            if let Some(
                b @ ('•' | '◦' | '▪' | '▫' | '‣' | '⁃' | '●' | '○' | '■' | '□' | '►' | '▸' | '➤'
                | '➢' | '∙' | '·'),
            ) = marker
            {
                let rest = &trimmed[b.len_utf8()..];
                if rest.starts_with(' ') || rest.starts_with('\t') {
                    out.push_str(indent);
                    out.push('-');
                    out.push_str(rest);
                    continue;
                }
            }
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests;

// SPDX-License-Identifier: AGPL-3.0-or-later

//! AsciiDoc's inline syntax: `*strong*`, `_emphasis_`, `` `monospace` ``,
//! `#mark#`, `^sup^`, `~sub~` (constrained and doubled), roles
//! (`[.line-through]#…#`), passthroughs (`+…+`, `++…++`, `+++…+++`,
//! `pass:[…]`), attribute references, typographic replacements, hard breaks,
//! URLs and `link:`, `mailto:`, `xref:` and `<<id>>`, `image:`, `kbd:`,
//! `btn:`, `menu:`, `footnote:`, `stem:`, anchors and index terms.
//!
//! Like Asciidoctor, passthroughs are taken out first (into placeholders),
//! then attributes are substituted, then the rest is read left to right.

use super::{Attrs, Ctx, PH_CLOSE, PH_OPEN, XREF};
use crate::model::*;
use std::collections::HashMap;

/// How far a closing mark is looked for (keeps a hostile line linear).
const MAX_SCAN: usize = 8192;

enum Pass {
    /// Shown as written, in the surrounding style.
    Text(String),
    /// TeX.
    Math(String),
    /// AsciiMath, which Kitab can't draw: shown as code.
    Code(String),
}

pub(super) fn parse(cx: &mut Ctx, text: &str, hardbreaks: bool, base: SpanStyle) -> Inlines {
    let mut passes = Vec::new();
    let stem = cx.attrs.get("stem").cloned().unwrap_or_default();
    let text = extract(text, &mut passes, &stem);
    let text = substitute_attrs(&text, &cx.attrs);
    let mut scan = Scan {
        cx,
        passes,
        hardbreaks,
    };
    let mut out = Vec::new();
    scan.run(&text, base, None, &mut out);
    while matches!(out.last(), Some(Inline::Break)) {
        out.pop();
    }
    out
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn find_within(hay: &str, needle: &str) -> Option<usize> {
    let mut end = hay.len().min(MAX_SCAN);
    while !hay.is_char_boundary(end) {
        end -= 1;
    }
    hay[..end].find(needle)
}

/// `s` starts with `[`: the text inside the matching `]` (with `\]`
/// unescaped) and the bytes up to and including it.
fn bracket(s: &str) -> Option<(String, usize)> {
    let mut depth = 0usize;
    let mut out = String::new();
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if i > MAX_SCAN {
            return None;
        }
        match c {
            '\\' if matches!(chars.peek(), Some((_, ']'))) => {
                out.push(']');
                chars.next();
            }
            '[' => {
                if depth > 0 {
                    out.push('[');
                }
                depth += 1;
            }
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some((out, i + 1));
                }
                out.push(']');
            }
            _ => out.push(c),
        }
    }
    None
}

fn placeholder(out: &mut String, passes: &mut Vec<Pass>, pass: Pass) {
    out.push(PH_OPEN);
    out.push_str(&passes.len().to_string());
    out.push(PH_CLOSE);
    passes.push(pass);
}

/// Take passthroughs and inline formulas out of `text` into `passes`.
fn extract(text: &str, passes: &mut Vec<Pass>, stem: &str) -> String {
    if !text.contains(['+', ':']) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let prev = text[..i].chars().next_back();
        let escaped = prev == Some('\\');
        let boundary = prev.is_none_or(|p| !is_word(p));
        if !escaped {
            if let Some(body) = rest.strip_prefix("+++")
                && let Some(end) = find_within(body, "+++")
                && end > 0
            {
                placeholder(&mut out, passes, Pass::Text(strip_tags(&body[..end])));
                i += 3 + end + 3;
                continue;
            }
            if boundary {
                let macros = [
                    ("pass:", 0u8),
                    ("stem:", 1),
                    ("latexmath:", 2),
                    ("asciimath:", 3),
                ];
                let mut hit = None;
                for (name, kind) in macros {
                    if let Some(after) = rest.strip_prefix(name) {
                        // Optional substitutions (`pass:q[…]`), then the brackets.
                        let subs = after.find('[').filter(|n| {
                            after[..*n]
                                .chars()
                                .all(|c| c.is_ascii_alphabetic() || c == ',')
                        });
                        if let Some(n) = subs
                            && let Some((body, len)) = bracket(&after[n..])
                        {
                            hit = Some((kind, body, name.len() + n + len));
                            break;
                        }
                    }
                }
                if let Some((kind, body, len)) = hit {
                    let pass = match kind {
                        0 => Pass::Text(strip_tags(&body)),
                        1 if matches!(stem, "latexmath" | "latex" | "tex") => Pass::Math(body),
                        2 => Pass::Math(body),
                        _ => Pass::Code(body),
                    };
                    placeholder(&mut out, passes, pass);
                    i += len;
                    continue;
                }
            }
            if let Some(body) = rest.strip_prefix("++")
                && let Some(end) = find_within(body, "++")
                && end > 0
            {
                placeholder(&mut out, passes, Pass::Text(body[..end].to_string()));
                i += 2 + end + 2;
                continue;
            }
            if let Some(body) = rest.strip_prefix('+')
                && prev.is_none_or(|p| !is_word(p) && !matches!(p, ';' | ':' | '+'))
                && body
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace() && c != '+')
                && let Some(end) = constrained_close(body, '+')
            {
                placeholder(&mut out, passes, Pass::Text(body[..end].to_string()));
                i += 1 + end + 1;
                continue;
            }
        }
        let c = rest.chars().next().unwrap_or(' ');
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// Where a constrained span's closing `mark` is in `body` (the text after
/// the opening one): after a non-space, not escaped, not before a word.
fn constrained_close(body: &str, mark: char) -> Option<usize> {
    let mut prev: Option<char> = None;
    for (j, c) in body.char_indices() {
        if j > MAX_SCAN {
            return None;
        }
        if c == mark
            && j > 0
            && prev.is_some_and(|p| !p.is_whitespace() && p != '\\')
            && body[j + c.len_utf8()..]
                .chars()
                .next()
                .is_none_or(|n| !is_word(n))
        {
            return Some(j);
        }
        prev = Some(c);
    }
    None
}

/// The text of a passthrough meant for an HTML page: tags dropped, and
/// `<script>`, `<style>` and the like dropped with their content (the
/// Markdown sanitiser's rules).
fn strip_tags(s: &str) -> String {
    if !s.contains('<') {
        return crate::html::decode_entities(s);
    }
    let mut swallowing = None;
    crate::html::pieces(s, &mut swallowing)
        .into_iter()
        .filter_map(|(p, _)| match p {
            crate::html::Piece::Text(t) => Some(t),
            crate::html::Piece::Break => Some(" ".into()),
            _ => None,
        })
        .collect()
}

/// `{name}` references replaced by the attribute's value; `\{name}` stays
/// as written, without the backslash. Unknown names stay too.
pub(super) fn substitute_attrs(text: &str, attrs: &HashMap<String, String>) -> String {
    if !text.contains('{') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while let Some(off) = text[i..].find('{') {
        let at = i + off;
        out.push_str(&text[i..at]);
        let rest = &text[at + 1..];
        let end = rest
            .char_indices()
            .take(64)
            .find(|(_, c)| !(c.is_alphanumeric() || *c == '_' || *c == '-'))
            .filter(|(_, c)| *c == '}')
            .map(|(e, _)| e)
            .filter(|e| *e > 0);
        match end {
            Some(e) => {
                let name = &rest[..e];
                let lower = name.to_ascii_lowercase();
                if at > 0 && text.as_bytes()[at - 1] == b'\\' {
                    out.pop();
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                } else if let Some(v) = attrs.get(&lower) {
                    out.push_str(v);
                } else if let Some(v) = builtin(&lower) {
                    out.push_str(v);
                } else {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
                i = at + 1 + e + 1;
            }
            None => {
                out.push('{');
                i = at + 1;
            }
        }
    }
    out.push_str(&text[i..]);
    out
}

/// Asciidoctor's character attributes.
fn builtin(name: &str) -> Option<&'static str> {
    Some(match name {
        "blank" | "empty" => "",
        "sp" => " ",
        "nbsp" => "\u{a0}",
        "zwsp" => "\u{200b}",
        "wj" => "\u{2060}",
        "apos" => "'",
        "quot" => "\"",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "deg" => "°",
        "plus" => "+",
        "brvbar" => "¦",
        "vbar" => "|",
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "startsb" => "[",
        "endsb" => "]",
        "caret" => "^",
        "asterisk" => "*",
        "tilde" => "~",
        "backslash" => "\\",
        "backtick" => "`",
        "two-colons" => "::",
        "two-semicolons" => ";;",
        "cpp" => "C++",
        "pp" => "++",
        _ => return None,
    })
}

/// Asciidoctor's replacements: © ® ™, dashes, ellipsis, arrows and the
/// typographic apostrophe.
fn replacements(t: &str) -> String {
    let mut s = t.to_string();
    if s.contains('(') {
        s = s
            .replace("(C)", "©")
            .replace("(R)", "®")
            .replace("(TM)", "™");
    }
    if s.contains("...") {
        s = s.replace("...", "…");
    }
    if s.contains(['-', '=', '<']) {
        s = s
            .replace("<-", "←")
            .replace("->", "→")
            .replace("=>", "⇒")
            .replace("<=", "⇐");
    }
    if !s.contains(['-', '\'']) {
        return s;
    }
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut k = 0;
    while k < chars.len() {
        let c = chars[k];
        let prev = k.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(k + 1).copied();
        if c == '-' && next == Some('-') {
            let after = chars.get(k + 2).copied();
            let words = prev.is_some_and(is_word) && after.is_some_and(is_word);
            let spaced = prev == Some(' ') && after.is_none_or(|a| a == ' ');
            if words || spaced {
                out.push('—');
                k += 2;
                continue;
            }
        }
        if c == '\''
            && prev.is_some_and(char::is_alphanumeric)
            && next.is_some_and(char::is_alphabetic)
        {
            out.push('’');
            k += 1;
            continue;
        }
        out.push(c);
        k += 1;
    }
    out
}

/// Add text, joined to the run before it when it looks the same.
fn push_run(out: &mut Inlines, t: &str, style: SpanStyle, link: Option<String>) {
    if t.is_empty() {
        return;
    }
    if let Some(Inline::Text {
        text,
        style: s,
        link: l,
    }) = out.last_mut()
        && *s == style
        && *l == link
        && !text.starts_with(XREF)
    {
        text.push_str(t);
        return;
    }
    out.push(Inline::Text {
        text: t.to_string(),
        style,
        link,
    });
}

/// Which style a quote mark gives.
fn quoted(style: SpanStyle, mark: char) -> SpanStyle {
    let mut s = style;
    match mark {
        '*' => s.bold = true,
        '_' => s.italic = true,
        '`' => s.code = true,
        '^' => s.sup = true,
        '~' => s.sub = true,
        _ => {}
    }
    s
}

struct Scan<'c> {
    cx: &'c mut Ctx,
    passes: Vec<Pass>,
    hardbreaks: bool,
}

impl Scan<'_> {
    fn flush(
        &self,
        plain: &mut String,
        style: SpanStyle,
        link: &Option<String>,
        out: &mut Inlines,
    ) {
        if plain.is_empty() {
            return;
        }
        let mut t = std::mem::take(plain);
        if t.contains('&') {
            t = crate::html::decode_entities(&t);
        }
        if !style.code && !style.math {
            t = replacements(&t);
        }
        push_run(out, &t, style, link.clone());
    }

    /// Placeholders in `s` replaced by their passthrough text (a link's target).
    fn resolve(&self, s: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(open) = rest.find(PH_OPEN) {
            out.push_str(&rest[..open]);
            let after = &rest[open + PH_OPEN.len_utf8()..];
            let Some(close) = after.find(PH_CLOSE) else {
                rest = after;
                continue;
            };
            if let Some(p) = after[..close]
                .parse::<usize>()
                .ok()
                .and_then(|n| self.passes.get(n))
            {
                match p {
                    Pass::Text(t) | Pass::Math(t) | Pass::Code(t) => out.push_str(t),
                }
            }
            rest = &after[close + PH_CLOSE.len_utf8()..];
        }
        out.push_str(rest);
        out
    }

    /// Read `s` in `style` (and under `link`) into `out`.
    fn run(&mut self, s: &str, style: SpanStyle, link: Option<String>, out: &mut Inlines) {
        let mut plain = String::new();
        let mut i = 0;
        while i < s.len() {
            let rest = &s[i..];
            let Some(c) = rest.chars().next() else { break };
            let prev = s[..i].chars().next_back();
            let boundary = prev.is_none_or(|p| !is_word(p));
            match c {
                '\\' => {
                    let next = rest[1..].chars().next();
                    if let Some(n) = next
                        && "*_`#~^+[{<(".contains(n)
                    {
                        plain.push(n);
                        i += 1 + n.len_utf8();
                        continue;
                    }
                    if url_scheme(&rest[1..]).is_some() {
                        let len = rest[1..]
                            .find(char::is_whitespace)
                            .unwrap_or(rest.len() - 1);
                        plain.push_str(&rest[1..1 + len]);
                        i += 1 + len;
                        continue;
                    }
                }
                PH_OPEN => {
                    let after = &rest[PH_OPEN.len_utf8()..];
                    if let Some(close) = after.find(PH_CLOSE)
                        && let Ok(n) = after[..close].parse::<usize>()
                        && n < self.passes.len()
                    {
                        self.flush(&mut plain, style, &link, out);
                        let (t, st) = match &self.passes[n] {
                            Pass::Text(t) => (t.clone(), style),
                            Pass::Math(t) => (
                                t.clone(),
                                SpanStyle {
                                    math: true,
                                    ..style
                                },
                            ),
                            Pass::Code(t) => (
                                t.clone(),
                                SpanStyle {
                                    code: true,
                                    ..style
                                },
                            ),
                        };
                        push_run(out, &t, st, link.clone());
                        i += PH_OPEN.len_utf8() + close + PH_CLOSE.len_utf8();
                        continue;
                    }
                }
                '\n' => {
                    if self.hardbreaks {
                        self.flush(&mut plain, style, &link, out);
                        out.push(Inline::Break);
                    } else {
                        plain.push(' ');
                    }
                    i += 1;
                    continue;
                }
                ' ' if rest.starts_with(" +\n") || rest == " +" => {
                    self.flush(&mut plain, style, &link, out);
                    out.push(Inline::Break);
                    i += if rest == " +" { 2 } else { 3 };
                    continue;
                }
                '*' | '_' | '`' | '#' => {
                    if let Some((inner, len)) = quote(s, i, c) {
                        self.flush(&mut plain, style, &link, out);
                        self.run(inner, quoted(style, c), link.clone(), out);
                        i += len;
                        continue;
                    }
                }
                '^' | '~' => {
                    if let Some(end) = rest[1..].find(c)
                        && end > 0
                        && end < 256
                        && !rest[1..1 + end].contains(char::is_whitespace)
                    {
                        self.flush(&mut plain, style, &link, out);
                        let inner = &rest[1..1 + end];
                        self.run(inner, quoted(style, c), link.clone(), out);
                        i += end + 2;
                        continue;
                    }
                }
                '[' => {
                    if let Some(len) = self.bracketed(s, i, style, &link, &mut plain, out) {
                        i += len;
                        continue;
                    }
                }
                '<' => {
                    if let Some(body) = rest.strip_prefix("<<")
                        && let Some(end) = find_within(body, ">>")
                        && end > 0
                        && !body[..end].contains('\n')
                    {
                        self.flush(&mut plain, style, &link, out);
                        let inner = &body[..end];
                        let (target, text) = match inner.split_once(',') {
                            Some((t, x)) => (t, Some(x.trim())),
                            None => (inner, None),
                        };
                        self.xref(target, text, style, out);
                        i += 2 + end + 2;
                        continue;
                    }
                    if link.is_none()
                        && url_scheme(&rest[1..]).is_some()
                        && let Some(end) = rest.find('>')
                        && !rest[..end].contains(char::is_whitespace)
                    {
                        self.flush(&mut plain, style, &link, out);
                        let url = &rest[1..end];
                        self.link(url, url, style, &link, out);
                        i += end + 1;
                        continue;
                    }
                }
                '(' => {
                    if let Some(body) = rest.strip_prefix("(((")
                        && let Some(end) = find_within(body, ")))")
                    {
                        i += 3 + end + 3;
                        continue;
                    }
                    if let Some(body) = rest.strip_prefix("((")
                        && let Some(end) = find_within(body, "))")
                        && end > 0
                    {
                        self.flush(&mut plain, style, &link, out);
                        self.run(&body[..end], style, link.clone(), out);
                        i += 2 + end + 2;
                        continue;
                    }
                }
                c if c.is_ascii_alphabetic() && boundary => {
                    if let Some(len) = self.inline_macro(rest, style, &link, &mut plain, out) {
                        i += len;
                        continue;
                    }
                }
                _ => {}
            }
            plain.push(c);
            i += c.len_utf8();
        }
        self.flush(&mut plain, style, &link, out);
    }

    /// `[[id]]`, `[[[ref]]]` and roles before a quote (`[.line-through]#…#`).
    fn bracketed(
        &mut self,
        s: &str,
        i: usize,
        style: SpanStyle,
        link: &Option<String>,
        plain: &mut String,
        out: &mut Inlines,
    ) -> Option<usize> {
        let rest = &s[i..];
        if let Some(body) = rest.strip_prefix("[[[")
            && let Some(end) = body.find("]]]").filter(|e| *e < 256)
        {
            let id = body[..end].split(',').next().unwrap_or("").trim();
            plain.push('[');
            plain.push_str(id);
            plain.push(']');
            return Some(3 + end + 3);
        }
        if let Some(body) = rest.strip_prefix("[[")
            && let Some(end) = body.find("]]").filter(|e| *e < 256)
            && !body[..end].contains(char::is_whitespace)
        {
            return Some(2 + end + 2);
        }
        // A role or id, then a quote.
        let close = rest.find(']').filter(|e| *e < 128)?;
        let attr = &rest[1..close];
        if attr.contains(char::is_whitespace) && !attr.starts_with('.') {
            return None;
        }
        let after = i + close + 1;
        let mark = s[after..].chars().next()?;
        if !matches!(mark, '#' | '*' | '_' | '`') {
            return None;
        }
        let (inner, len) = quote(s, after, mark)?;
        self.flush(plain, style, link, out);
        let mut st = quoted(style, mark);
        if attr
            .split(['.', ' '])
            .any(|r| r == "line-through" || r == "strike" || r == "del")
        {
            st.strike = true;
        }
        self.run(inner, st, link.clone(), out);
        Some(close + 1 + len)
    }

    /// A URL or a named inline macro at the start of `rest`.
    fn inline_macro(
        &mut self,
        rest: &str,
        style: SpanStyle,
        link: &Option<String>,
        plain: &mut String,
        out: &mut Inlines,
    ) -> Option<usize> {
        // Text already inside a link isn't linked again.
        if let Some(scheme) = url_scheme(rest).filter(|_| link.is_none()) {
            let end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '<' | '>' | '"'))
                .unwrap_or(rest.len());
            let mut url = &rest[..end];
            if url.len() <= scheme {
                return None;
            }
            if rest[end..].starts_with('[')
                && let Some((text, len)) = bracket(&rest[end..])
            {
                self.flush(plain, style, link, out);
                let text = link_text(&text);
                let target = self.resolve(url);
                let shown = if text.is_empty() {
                    target.clone()
                } else {
                    text
                };
                self.link(&target, &shown, style, link, out);
                return Some(end + len);
            }
            // Trailing punctuation belongs to the sentence.
            while let Some(last) = url.chars().last() {
                let unbalanced = last == ')' && url.matches('(').count() < url.matches(')').count();
                if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'') || unbalanced {
                    url = &url[..url.len() - 1];
                } else {
                    break;
                }
            }
            if url.len() <= scheme {
                return None;
            }
            self.flush(plain, style, link, out);
            let target = self.resolve(url);
            self.link(&target, &target, style, link, out);
            return Some(url.len());
        }
        let colon = rest.find(':').filter(|c| *c <= 12)?;
        let name = &rest[..colon];
        if !name.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        let after = &rest[colon + 1..];
        let open = after.find('[').filter(|o| *o <= 1024)?;
        let target = &after[..open];
        if target.contains(char::is_whitespace) || target.starts_with(':') {
            return None;
        }
        let (body, blen) = bracket(&after[open..])?;
        let len = colon + 1 + open + blen;
        match name {
            "link" => {
                self.flush(plain, style, link, out);
                let target = self.resolve(target);
                let text = link_text(&body);
                let shown = if text.is_empty() {
                    target.clone()
                } else {
                    text
                };
                self.link(&target, &shown, style, link, out);
            }
            "mailto" => {
                self.flush(plain, style, link, out);
                let text = link_text(&body);
                let shown = if text.is_empty() {
                    target.to_string()
                } else {
                    text
                };
                self.link(&format!("mailto:{target}"), &shown, style, link, out);
            }
            "xref" => {
                self.flush(plain, style, link, out);
                let text = link_text(&body);
                self.xref(
                    target,
                    Some(text.as_str()).filter(|t| !t.is_empty()),
                    style,
                    out,
                );
            }
            "image" => {
                self.flush(plain, style, link, out);
                let mut attrs = Attrs::default();
                attrs.add_list(&body);
                let target = self.resolve(target);
                out.push(self.cx.image(&target, &attrs));
            }
            "kbd" if target.is_empty() => {
                self.flush(plain, style, link, out);
                let keys: Vec<&str> = if body.trim() == "+" || body.trim() == "," {
                    vec![body.trim()]
                } else {
                    body.split(['+', ','])
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .collect()
                };
                for (n, k) in keys.iter().enumerate() {
                    if n > 0 {
                        push_run(out, "+", style, link.clone());
                    }
                    push_run(out, k, SpanStyle { kbd: true, ..style }, link.clone());
                }
            }
            "btn" if target.is_empty() => {
                self.flush(plain, style, link, out);
                push_run(
                    out,
                    body.trim(),
                    SpanStyle {
                        bold: true,
                        ..style
                    },
                    link.clone(),
                );
            }
            "menu" => {
                self.flush(plain, style, link, out);
                let mut parts = vec![target.trim().to_string()];
                parts.extend(
                    body.split(['>', ','])
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty()),
                );
                push_run(
                    out,
                    &parts.join(" › "),
                    SpanStyle {
                        bold: true,
                        ..style
                    },
                    link.clone(),
                );
            }
            "footnote" | "footnoteref" => {
                self.flush(plain, style, link, out);
                let (id, text) = if name == "footnoteref" {
                    match body.split_once(',') {
                        Some((id, t)) => (id.trim().to_string(), t.trim().to_string()),
                        None => (body.trim().to_string(), String::new()),
                    }
                } else {
                    (target.trim().to_string(), body.trim().to_string())
                };
                self.footnote(&id, &text, out);
            }
            "anchor" | "indexterm" | "icon" => {}
            "indexterm2" => {
                self.flush(plain, style, link, out);
                self.run(&body, style, link.clone(), out);
            }
            _ => return None,
        }
        Some(len)
    }

    /// A link with `text` shown, or just the text when `target` isn't allowed.
    fn link(
        &mut self,
        target: &str,
        text: &str,
        style: SpanStyle,
        outer: &Option<String>,
        out: &mut Inlines,
    ) {
        let target = target.trim().trim_end_matches('^');
        let link = if crate::html::safe_target(target) {
            Some(target.to_string())
        } else {
            outer.clone()
        };
        self.run(text, style, link, out);
    }

    /// `<<id>>`, `<<id,text>>`, `xref:file.adoc#id[text]`.
    fn xref(&mut self, target: &str, text: Option<&str>, style: SpanStyle, out: &mut Inlines) {
        let target = target.trim();
        let (href, key) = match target.split_once('#') {
            Some(("", frag)) => (format!("#{frag}"), Some(frag)),
            Some((path, frag)) => {
                let path = if path.contains('.') {
                    path.to_string()
                } else {
                    format!("{path}.adoc")
                };
                (format!("{path}#{frag}"), None)
            }
            None if target.contains('.') && !target.contains(' ') => (target.to_string(), None),
            None => (format!("#{target}"), Some(target)),
        };
        let link = crate::html::safe_target(&href).then_some(href);
        match (text, key) {
            (Some(t), _) => self.run(t, style, link, out),
            (None, Some(key)) => out.push(Inline::Text {
                text: format!("{XREF}{key}"),
                style,
                link,
            }),
            (None, None) => push_run(out, target, style, link),
        }
    }

    /// `footnote:[text]`, `footnote:id[text]` and `footnote:id[]` (the
    /// same note again).
    fn footnote(&mut self, id: &str, text: &str, out: &mut Inlines) {
        if !id.is_empty()
            && let Some(&number) = self.cx.footnote_ids.get(id)
        {
            out.push(Inline::FootnoteRef {
                label: id.to_string(),
                number,
            });
            return;
        }
        if text.is_empty() {
            return;
        }
        self.cx.footnote_count += 1;
        let number = self.cx.footnote_count;
        let label = if id.is_empty() {
            number.to_string()
        } else {
            self.cx.footnote_ids.insert(id.to_string(), number);
            id.to_string()
        };
        let mut body = Vec::new();
        self.run(text, SpanStyle::default(), None, &mut body);
        self.cx.footnotes.push(Block::Footnote {
            label: label.clone(),
            number,
            body: vec![Block::Paragraph(body)],
        });
        out.push(Inline::FootnoteRef { label, number });
    }
}

/// A link's shown text from its brackets: the first attribute, without a
/// trailing `^` (open in a new window).
fn link_text(body: &str) -> String {
    let body = body.trim();
    let first = if body.contains('=') {
        let parts = super::split_attr_list(body);
        parts
            .into_iter()
            .find(|p| !p.contains('='))
            .map(|p| super::unquote(p.trim()).to_string())
            .unwrap_or_default()
    } else {
        super::unquote(body).to_string()
    };
    first.trim_end_matches('^').to_string()
}

/// The length of a URL scheme (`https://`) at the start of `s`.
fn url_scheme(s: &str) -> Option<usize> {
    ["https://", "http://", "ftp://", "irc://"]
        .iter()
        .find(|p| s.len() > p.len() && s.get(..p.len()).is_some_and(|h| h.eq_ignore_ascii_case(p)))
        .map(|p| p.len())
}

/// A quote starting at byte `i` of `s` with `mark`: the text inside and
/// the bytes it takes. Doubled marks (`**`) work anywhere; single ones only
/// at word edges.
fn quote(s: &str, i: usize, mark: char) -> Option<(&str, usize)> {
    let rest = &s[i..];
    let pair: String = [mark, mark].iter().collect();
    if let Some(body) = rest.strip_prefix(pair.as_str())
        && let Some(end) = find_within(body, &pair)
        && end > 0
    {
        return Some((&body[..end], 2 + end + 2));
    }
    let prev = s[..i].chars().next_back();
    if prev.is_some_and(|p| is_word(p) || matches!(p, ';' | ':' | '}' | '\\')) {
        return None;
    }
    let body = &rest[1..];
    let first = body.chars().next()?;
    if first.is_whitespace() || first == mark {
        return None;
    }
    let end = constrained_close(body, mark)?;
    Some((&body[..end], 1 + end + 1))
}

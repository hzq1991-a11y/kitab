// SPDX-License-Identifier: AGPL-3.0-or-later

//! What a text or data file is called, and its icon, for the tab, the
//! editor's toolbar and the status bar: "TOML", "systemd unit", "Git ignore
//! list". Its colours come from [`kitab_md::code::Lang`], which many kinds
//! share (TOML, `.desktop` files and systemd units all colour as settings).

use kitab_md::code::Lang;
use std::path::Path;

/// A file kind: its name and its icon (a name in `assets/icons`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileKind {
    pub label: &'static str,
    pub icon: &'static str,
}

const fn kind(label: &'static str, icon: &'static str) -> FileKind {
    FileKind { label, icon }
}

/// Whole file names (lower case).
const NAMES: &[(&str, FileKind)] = &[
    (".gitignore", kind("Git ignore list", "eye-off")),
    (".dockerignore", kind("Docker ignore list", "eye-off")),
    (".npmignore", kind("npm ignore list", "eye-off")),
    (".gitattributes", kind("Git attributes", "settings")),
    (".gitconfig", kind("Git config", "settings")),
    (".gitmodules", kind("Git submodules", "settings")),
    (".editorconfig", kind("EditorConfig", "settings")),
    (".npmrc", kind("npm settings", "settings")),
    (".babelrc", kind("Babel settings", "braces")),
    (".eslintrc", kind("ESLint settings", "braces")),
    (".prettierrc", kind("Prettier settings", "braces")),
    (".jshintrc", kind("JSHint settings", "braces")),
    (".swcrc", kind("SWC settings", "braces")),
    (".stylelintrc", kind("Stylelint settings", "braces")),
    ("hosts", kind("Hosts file", "settings")),
    ("fstab", kind("File systems table", "settings")),
    ("crontab", kind("Cron table", "clock")),
    ("license", kind("License", "text")),
    ("licence", kind("Licence", "text")),
    ("copying", kind("License", "text")),
    ("authors", kind("Authors", "text")),
    ("notice", kind("Notice", "text")),
];

/// Extensions (lower case).
const EXTENSIONS: &[(&str, FileKind)] = &[
    ("json", kind("JSON", "braces")),
    ("jsonc", kind("JSON with comments", "braces")),
    ("json5", kind("JSON5", "braces")),
    ("geojson", kind("GeoJSON", "braces")),
    ("webmanifest", kind("Web app manifest", "braces")),
    ("har", kind("HTTP archive", "braces")),
    ("code-workspace", kind("Code workspace", "braces")),
    ("jsonl", kind("JSON Lines", "braces")),
    ("ndjson", kind("JSON Lines", "braces")),
    ("ini", kind("INI settings", "settings")),
    ("cfg", kind("Settings", "settings")),
    ("conf", kind("Settings", "settings")),
    ("toml", kind("TOML", "settings")),
    ("properties", kind("Properties", "settings")),
    ("desktop", kind("Desktop entry", "settings")),
    ("service", kind("systemd service", "settings")),
    ("timer", kind("systemd timer", "clock")),
    ("socket", kind("systemd socket", "settings")),
    ("mount", kind("systemd mount", "settings")),
    ("inf", kind("Setup information", "settings")),
    ("url", kind("Internet shortcut", "link")),
    ("reg", kind("Registry file", "settings")),
    ("env", kind("Environment", "lock")),
    ("log", kind("Log", "log")),
    ("gitignore", kind("Git ignore list", "eye-off")),
    ("dockerignore", kind("Docker ignore list", "eye-off")),
    ("npmignore", kind("npm ignore list", "eye-off")),
    ("csv", kind("CSV", "table")),
    ("tsv", kind("TSV", "table")),
    ("srt", kind("Subtitles", "captions")),
    ("vtt", kind("Subtitles", "captions")),
    ("txt", kind("Plain text", "text")),
];

/// The kind of a text or data file Kitab edits, by its name; `None` for
/// anything else (books, PDFs, Markdown).
pub fn file_kind(path: &Path) -> Option<FileKind> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name == ".env" || name.starts_with(".env.") {
        return Some(kind("Environment", "lock"));
    }
    if let Some((_, k)) = NAMES.iter().find(|(n, _)| *n == name) {
        return Some(*k);
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e)?;
    if let Some((_, k)) = EXTENSIONS.iter().find(|(e, _)| *e == ext) {
        return Some(*k);
    }
    // A language Kitab knows by another route: its own name.
    Lang::from_path(path).map(|l| kind(l.label(), "text"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(p: &str) -> Option<(&'static str, &'static str)> {
        file_kind(Path::new(p)).map(|k| (k.label, k.icon))
    }

    #[test]
    fn kinds_by_name_and_extension() {
        assert_eq!(k("data.csv"), Some(("CSV", "table")));
        assert_eq!(k("DATA.TSV"), Some(("TSV", "table")));
        assert_eq!(k(".gitignore"), Some(("Git ignore list", "eye-off")));
        assert_eq!(
            k("/srv/app/.dockerignore"),
            Some(("Docker ignore list", "eye-off"))
        );
        assert_eq!(k("Cargo.toml"), Some(("TOML", "settings")));
        assert_eq!(k("backup.service"), Some(("systemd service", "settings")));
        assert_eq!(k("nightly.timer"), Some(("systemd timer", "clock")));
        assert_eq!(k(".env.local"), Some(("Environment", "lock")));
        assert_eq!(k("server.log"), Some(("Log", "log")));
        assert_eq!(k("talk.vtt"), Some(("Subtitles", "captions")));
        assert_eq!(k("/etc/hosts"), Some(("Hosts file", "settings")));
        assert_eq!(k("LICENSE"), Some(("License", "text")));
        assert_eq!(k("a.pdf"), None);
        assert_eq!(k("README.md"), None);
    }

    /// Every file the editor opens has a kind, so the tab, toolbar and
    /// status bar never fall back to a bare "Plain text" for a known type.
    #[test]
    fn every_editor_extension_has_its_own_kind() {
        for e in kitab_md::code::CODE_EXTENSIONS {
            let kind = file_kind(Path::new(&format!("x.{e}"))).unwrap_or_else(|| panic!("{e}"));
            assert!(
                EXTENSIONS.iter().any(|(x, _)| x == e),
                "{e}: {kind:?} is a fallback"
            );
        }
        // Every icon named is one the app has.
        let icons = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/icons"))
            .unwrap_or_else(|e| panic!("{e}"))
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .collect::<Vec<_>>();
        for (_, k) in NAMES.iter().chain(EXTENSIONS) {
            assert!(icons.contains(&format!("{}.svg", k.icon)), "{}", k.icon);
        }
    }
}

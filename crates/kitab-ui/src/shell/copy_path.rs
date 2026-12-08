// SPDX-License-Identifier: AGPL-3.0-or-later

//! Copy the active tab's local file path. Home and Settings leave the clipboard alone.

use super::Workspace;
use gpui::{ClipboardItem, Context};
use std::path::Path;

impl Workspace {
    pub(super) fn copy_file_path(&self, cx: &mut Context<Self>) {
        let path = self.active_reader().map(|reader| &reader.read(cx).path);
        let Some(text) = file_path_text(self.settings.is_some(), path.map(|p| p.as_path())) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

/// Resolve relative paths without filesystem I/O (a disconnected share must
/// not block the UI). Keep Unicode and spaces verbatim, without shell quotes
/// or file:// URL encoding. A path that cannot be represented faithfully as
/// text leaves the clipboard untouched too.
fn file_path_text(settings_open: bool, path: Option<&Path>) -> Option<String> {
    if settings_open {
        return None;
    }
    let path = path.filter(|path| !path.as_os_str().is_empty())?;
    let absolute = std::path::absolute(path).ok()?;
    Some(absolute.to_str()?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::file_path_text;
    use std::path::Path;

    #[test]
    fn home_settings_and_no_file_leave_the_clipboard_alone() {
        assert_eq!(file_path_text(false, None), None);
        assert_eq!(file_path_text(true, Some(Path::new("book.pdf"))), None);
        assert_eq!(file_path_text(false, Some(Path::new(""))), None);
    }

    #[test]
    fn chinese_and_spaces_are_plain_absolute_path_text() {
        let path = Path::new("资料 文件夹/中文 书籍.pdf");
        let text = file_path_text(false, Some(path)).expect("a Unicode local path");
        assert!(Path::new(&text).is_absolute());
        assert!(text.ends_with("中文 书籍.pdf"));
        assert!(text.contains("资料 文件夹"));
        assert!(!text.contains("%20"));
        assert!(!text.starts_with('"'));
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_paths_stay_local_paths() {
        for path in [
            r"C:\资料 文件夹\中文 书籍.pdf",
            r"\\server\共享 文件夹\中文 书籍.pdf",
        ] {
            assert_eq!(
                file_path_text(false, Some(Path::new(path))).as_deref(),
                Some(path)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_paths_are_not_copied_lossily() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let path = Path::new(OsStr::from_bytes(b"/tmp/book-\xff.pdf"));
        assert_eq!(file_path_text(false, Some(path)), None);
    }
}

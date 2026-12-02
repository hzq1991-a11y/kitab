// SPDX-License-Identifier: AGPL-3.0-or-later

//! Platform code for Kitab Reader (PLAN.md §3.9). The only crate besides
//! kitab-mupdf, kitab-print and kitab-sign allowed `unsafe` (AGENTS.md rule 10).

pub mod assoc;
pub mod cli_path;
pub mod context_menu;
pub mod instance;
#[cfg(windows)]
pub mod splash;
pub mod trace;
pub mod trash;
pub mod wiki;
pub mod xdg;

/// The upstream project's page: linked from About and Help › Kitab on GitHub.
///
/// The update check that used to live beside it was removed in this fork (D29): the app is
/// too far from upstream for its releases to be installable.
pub const REPO: &str = "https://github.com/t21dev/kitab";
/// The guide's address, as About links it.
pub const DOCS: &str = "https://kitab.t21.dev/docs";
/// Where Help › Report a problem opens its issue.
pub const NEW_ISSUE: &str = "https://github.com/t21dev/kitab/issues/new/choose";

/// The package manager that sets up Kitab's file types when it isn't Kitab's own business:
/// Flatpak (whose sandbox gives Kitab no network either), or the Microsoft Store (an MSIX
/// package, whose manifest declares the file types).
pub fn managed_by() -> Option<&'static str> {
    if packaged() {
        return Some("the Microsoft Store");
    }
    std::env::var_os("FLATPAK_ID").map(|_| "Flatpak")
}

/// The system curl used by explicit lookups, independent of release updates.
/// Prefer its absolute system path so the working directory cannot shadow it.
pub(crate) fn curl() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            let path = PathBuf::from(root).join("System32").join("curl.exe");
            if path.is_file() {
                return path;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        return "/usr/bin/curl".into();
    }
    #[allow(unreachable_code)]
    "curl".into()
}

#[cfg(all(windows, feature = "input"))]
pub mod input;

use std::path::PathBuf;

/// Whether Kitab runs from an MSIX package (the Microsoft Store build,
/// packaging/windows/msix). Its manifest then declares the file types and
/// thumbnails, and the Store installs updates.
pub fn packaged() -> bool {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        use windows::Win32::Foundation::APPMODEL_ERROR_NO_PACKAGE;
        use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;
        static PACKAGED: OnceLock<bool> = OnceLock::new();
        *PACKAGED.get_or_init(|| {
            let mut len = 0u32;
            // SAFETY: asks only for the name's length (no buffer); a packaged
            // process answers ERROR_INSUFFICIENT_BUFFER, any other one
            // APPMODEL_ERROR_NO_PACKAGE.
            let r = unsafe { GetCurrentPackageFullName(&mut len, None) };
            r != APPMODEL_ERROR_NO_PACKAGE
        })
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Today's date on this computer's clock and time zone, "YYYY-MM-DD"
/// (reading streaks count the user's own days).
pub fn local_today() -> String {
    #[cfg(windows)]
    {
        // SAFETY: GetLocalTime only fills the struct it is given.
        let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        format!("{:04}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay)
    }
    #[cfg(unix)]
    {
        // SAFETY: time(NULL) reads the clock; localtime_r writes only into
        // the zeroed struct passed to it and is thread-safe.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return String::new();
            }
            format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            )
        }
    }
}

/// The Windows session this process runs in (the screen, or a Remote
/// Desktop sign-in); 0 elsewhere. Two sessions of one user are two Kitabs.
pub fn session_id() -> u32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        use windows::Win32::System::Threading::GetCurrentProcessId;
        let mut id = 0u32;
        // SAFETY: plain Win32 calls; `id` outlives the call.
        unsafe {
            let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut id);
        }
        id
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// The environment variable a relaunched Kitab finds its predecessor's
/// process id in ([`relaunch`], [`wait_for_predecessor`]).
const AFTER_PID: &str = "KITAB_AFTER_PID";

/// Start Kitab again once this process has gone (a restart after a
/// problem). The new one waits for this one to exit before it claims the
/// single-instance pipe, so it doesn't hand itself back to the old one.
pub fn relaunch() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    std::process::Command::new(exe)
        .env(AFTER_PID, std::process::id().to_string())
        .spawn()
        .map(|_| ())
}

/// In a relaunched Kitab: wait (at most 10 s) for the one that started it
/// to exit. Does nothing otherwise.
pub fn wait_for_predecessor() {
    let Some(pid) = std::env::var(AFTER_PID)
        .ok()
        .and_then(|p| p.parse::<u32>().ok())
    else {
        return;
    };
    // SAFETY: removing an env var at start-up, before any other thread runs.
    unsafe { std::env::remove_var(AFTER_PID) };
    wait_for_exit(pid, std::time::Duration::from_secs(10));
}

fn wait_for_exit(pid: u32, limit: std::time::Duration) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };
        // SAFETY: plain Win32 calls; the handle is closed before returning.
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                let _ = WaitForSingleObject(h, limit.as_millis() as u32);
                let _ = CloseHandle(h);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let start = std::time::Instant::now();
        // Linux shows live processes in /proc; elsewhere wait a moment.
        let proc = std::path::Path::new("/proc").join(pid.to_string());
        if std::path::Path::new("/proc/self").exists() {
            while proc.exists() && start.elapsed() < limit {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        } else {
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    }
}

/// The folder of a portable Kitab (a `portable` file next to the
/// executable), or None for an installed one.
pub fn portable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    dir.join("portable").is_file().then(|| dir.to_path_buf())
}

/// Whether two paths name the same file. Links and junctions are resolved
/// first, so Scoop's `apps\kitab\current\kitab.exe` matches the version folder it
/// points at. When a path can't be resolved, its text is compared
/// ignoring case.
pub fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

/// Kitab's data folder (PRIVACY.md): `%APPDATA%\t21\Kitab`,
/// `~/Library/Application Support/dev.t21.kitab`, `$XDG_DATA_HOME/kitab`.
/// A `portable` file next to the executable puts it in `data/` beside it.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = portable_dir() {
        return Some(dir.join("data"));
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("t21").join("Kitab"))
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support/dev.t21.kitab"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
            .map(|d| d.join("kitab"))
    }
}

/// Show `path` selected in the system file manager. Spawns the file manager and
/// returns; call it off the UI thread.
pub fn reveal_in_folder(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // explorer parses its own command line: `/select,"C:\a b\c.pdf"`.
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()
            .map(|_| ())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open")
            .arg(dir)
            .spawn()
            .map(|_| ())
    }
}

/// Keep a window off the screen while it draws its first frame (`true`),
/// then let it appear (`false`), with no visible step in between. The window
/// is shown and renders as usual; DWM just doesn't composite it. Windows
/// only; elsewhere this does nothing.
pub fn cloak_window(hwnd: isize, cloaked: bool) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
        // A Win32 BOOL.
        let value: i32 = i32::from(cloaked);
        // SAFETY: `hwnd` is the app's own live top-level window; the attribute
        // value is a BOOL of the size passed.
        let _ = unsafe {
            DwmSetWindowAttribute(
                HWND(hwnd as *mut core::ffi::c_void),
                DWMWA_CLOAK,
                (&value as *const i32).cast(),
                std::mem::size_of::<i32>() as u32,
            )
        };
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, cloaked);
    }
}

/// Whether DWM keeps a window off the screen (cloaked). Benchmarks count a
/// window as shown only once it isn't. Windows only; `false` elsewhere.
pub fn is_cloaked(hwnd: isize) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
        let mut value: u32 = 0;
        // SAFETY: the attribute is a DWORD written into `value`, whose size is passed.
        let ok = unsafe {
            DwmGetWindowAttribute(
                HWND(hwnd as *mut core::ffi::c_void),
                DWMWA_CLOAKED,
                (&mut value as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        ok.is_ok() && value != 0
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        false
    }
}

/// The window's normal (not maximised) rectangle in Windows' own pixels
/// (left, top, right, bottom), and whether it's maximised: what Kitab saves
/// to put the window back exactly, on whichever monitor, at any scaling.
/// Windows only; `None` elsewhere.
pub fn window_placement(hwnd: isize) -> Option<([i32; 4], bool)> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowPlacement, SW_SHOWMAXIMIZED, WINDOWPLACEMENT,
        };
        let mut p = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: the app's own window; `p` states its size.
        unsafe { GetWindowPlacement(HWND(hwnd as *mut core::ffi::c_void), &mut p) }.ok()?;
        let r = p.rcNormalPosition;
        Some((
            [r.left, r.top, r.right, r.bottom],
            p.showCmd == SW_SHOWMAXIMIZED.0 as u32,
        ))
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        None
    }
}

/// Put the window back where `window_placement` found it, if that rectangle
/// is still on a monitor. Returns whether it did. Windows only.
pub fn set_window_placement(hwnd: isize, rect: [i32; 4], maximized: bool) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowPlacement, SW_SHOWMAXIMIZED, SW_SHOWNORMAL, SetWindowPlacement,
            WINDOWPLACEMENT,
        };
        let r = RECT {
            left: rect[0],
            top: rect[1],
            right: rect[2],
            bottom: rect[3],
        };
        if r.right - r.left < 200 || r.bottom - r.top < 150 {
            return false;
        }
        // SAFETY: a plain query on a rectangle.
        if unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONULL) }.is_invalid() {
            return false;
        }
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        let mut p = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: the app's own window; `p` states its size.
        if unsafe { GetWindowPlacement(hwnd, &mut p) }.is_err() {
            return false;
        }
        p.rcNormalPosition = r;
        p.showCmd = if maximized {
            SW_SHOWMAXIMIZED.0 as u32
        } else {
            SW_SHOWNORMAL.0 as u32
        };
        // SAFETY: as above.
        unsafe { SetWindowPlacement(hwnd, &p) }.is_ok()
    }
    #[cfg(not(windows))]
    {
        let _ = (hwnd, rect, maximized);
        false
    }
}

/// Make the window take a new interface size now: send it a DPI-changed
/// message with its own DPI and rectangle, which GPUI (patch 10) answers by
/// recomputing its scale and laying the window out again. Call it outside
/// any GPUI update (the window handles the message before this returns).
/// Windows only.
pub fn refresh_window_scale(hwnd: isize) {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{HWND, LPARAM, RECT, WPARAM};
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SendMessageW, WM_DPICHANGED};
        let hwnd = HWND(hwnd as *mut core::ffi::c_void);
        // SAFETY: the app's own window; `rect` outlives the synchronous send.
        unsafe {
            let dpi = GetDpiForWindow(hwnd) as usize;
            let mut rect = RECT::default();
            if dpi == 0 || GetWindowRect(hwnd, &mut rect).is_err() {
                return;
            }
            SendMessageW(
                hwnd,
                WM_DPICHANGED,
                Some(WPARAM(dpi | (dpi << 16))),
                Some(LPARAM(&rect as *const RECT as isize)),
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
    }
}

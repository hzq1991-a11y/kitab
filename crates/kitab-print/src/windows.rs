// SPDX-License-Identifier: AGPL-3.0-or-later

//! Windows printing: the standard print dialog (`PrintDlgEx`) picks the
//! printer and copies, then GDI takes one bitmap per page
//! (`StartDoc`/`StartPage`/`StretchDIBits`). Runs on a worker thread, never
//! the UI thread: the dialog is modal to Kitab's window from there.

use crate::{Chosen, Paper, Placement};
use std::path::Path;
use windows::Win32::Foundation::{HGLOBAL, HWND};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDCW, DEVMODEW, DIB_RGB_COLORS, DM_IN_BUFFER,
    DM_ORIENTATION, DM_OUT_BUFFER, DMORIENT_LANDSCAPE, DMORIENT_PORTRAIT, DeleteDC, GetDeviceCaps,
    HALFTONE, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT, PHYSICALOFFSETX,
    PHYSICALOFFSETY, PHYSICALWIDTH, ResetDCW, SRCCOPY, SetStretchBltMode, StretchDIBits, VERTRES,
};
use windows::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, OpenPrinterW, PRINTER_HANDLE,
};
use windows::Win32::Storage::Xps::{AbortDoc, DOCINFOW, EndDoc, EndPage, StartDocW, StartPage};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Controls::Dialogs::{
    DEVNAMES, PD_CURRENTPAGE, PD_NOCURRENTPAGE, PD_NOPAGENUMS, PD_NOSELECTION, PD_PAGENUMS,
    PD_RESULT_PRINT, PD_RETURNDC, PD_USEDEVMODECOPIESANDCOLLATE, PRINTDLGEXW, PRINTPAGERANGE,
    PrintDlgExW,
};
use windows::core::{HSTRING, PCWSTR};

/// `START_PAGE_GENERAL`: open the dialog on its General page.
const START_PAGE_GENERAL: u32 = 0xFFFF_FFFF;

/// A printer chosen in the dialog, with its device context.
/// Run the print dialog in a single-threaded COM apartment, which
/// `PrintDlgEx` needs. Call it on the UI thread (already one, since GPUI
/// sets up OLE there) from a task outside any GPUI update: on a pooled
/// background thread (multi-threaded COM) the dialog crashed in combase.dll,
/// and on a thread of its own it never appeared. Anywhere COM can't be set
/// up this way, it says so instead of crashing.
fn on_dialog_thread<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    // SAFETY: balanced below; S_FALSE (already initialised) also counts.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_err() {
        return Err(format!(
            "Windows couldn't open the print dialog here ({hr:?})"
        ));
    }
    let out = f();
    // SAFETY: balances the successful CoInitializeEx above.
    unsafe { CoUninitialize() };
    out
}

/// An aligned, complete DEVMODE, including the driver's opaque trailing bytes.
/// Word storage avoids casting a byte-aligned Vec<u8> to a DEVMODEW reference.
#[derive(Clone)]
struct DeviceMode {
    words: Vec<usize>,
    bytes: usize,
}

impl DeviceMode {
    fn allocate(bytes: usize) -> Result<Self, String> {
        if !(std::mem::size_of::<DEVMODEW>()..=16 * 1024 * 1024).contains(&bytes) {
            return Err("The printer returned an invalid settings size.".into());
        }
        Ok(Self {
            words: vec![0; bytes.div_ceil(std::mem::size_of::<usize>())],
            bytes,
        })
    }

    fn ptr(&self) -> *const DEVMODEW {
        self.words.as_ptr().cast()
    }

    fn ptr_mut(&mut self) -> *mut DEVMODEW {
        self.words.as_mut_ptr().cast()
    }

    fn validate(&self) -> Result<(), String> {
        // SAFETY: allocate enforces the public structure size and word alignment.
        let mode = unsafe { &*self.ptr() };
        if usize::from(mode.dmSize) < std::mem::size_of::<DEVMODEW>()
            || usize::from(mode.dmSize) + usize::from(mode.dmDriverExtra) > self.bytes
        {
            return Err("The printer returned truncated settings.".into());
        }
        Ok(())
    }

    fn from_global(h: HGLOBAL) -> Result<Self, String> {
        if h.is_invalid() {
            return Err("The printer returned no settings.".into());
        }
        // SAFETY: the dialog owns this allocation until dialog_printer frees it.
        let bytes = unsafe { GlobalSize(h) };
        let mut mode = Self::allocate(bytes)?;
        // SAFETY: lock the live allocation before copying its bounded bytes.
        let ptr = unsafe { GlobalLock(h) };
        if ptr.is_null() {
            return Err("The printer settings could not be read.".into());
        }
        // SAFETY: both buffers hold at least `bytes`, never overlap, and stay live.
        unsafe { std::ptr::copy_nonoverlapping(ptr.cast::<u8>(), mode.ptr_mut().cast(), bytes) };
        let _ = unsafe { GlobalUnlock(h) };
        mode.validate()?;
        Ok(mode)
    }

    fn default_for(name: &str) -> Result<Self, String> {
        let printer = OpenDevice::new(name)?;
        let name = HSTRING::from(name);
        // SAFETY: the first call only asks the driver for its allocation size.
        let bytes = unsafe { DocumentPropertiesW(None, printer.0, &name, None, None, 0) };
        let mut mode = Self::allocate(usize::try_from(bytes).unwrap_or(0))?;
        // SAFETY: an aligned output allocation of exactly the driver-requested size.
        let result = unsafe {
            DocumentPropertiesW(
                None,
                printer.0,
                &name,
                Some(mode.ptr_mut()),
                None,
                DM_OUT_BUFFER.0,
            )
        };
        if result != 1 {
            return Err("The printer settings could not be loaded.".into());
        }
        mode.validate()?;
        Ok(mode)
    }
}

struct OpenDevice(PRINTER_HANDLE);

impl OpenDevice {
    fn new(name: &str) -> Result<Self, String> {
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: a valid output pointer and a string that outlives the call.
        unsafe { OpenPrinterW(&HSTRING::from(name), &mut handle, None) }
            .map_err(|e| format!("The printer could not be opened: {e}"))?;
        Ok(Self(handle))
    }
}

impl Drop for OpenDevice {
    fn drop(&mut self) {
        // SAFETY: owns one successful OpenPrinterW handle.
        let _ = unsafe { ClosePrinter(self.0) };
    }
}

pub struct Printer {
    dc: HDC,
    name: String,
    mode: DeviceMode,
    started: bool,
}

// SAFETY: the device context is used from one thread at a time (the print
// job's worker); `Printer` is moved to it, never shared.
unsafe impl Send for Printer {}

/// The most ranges the dialog takes ("1-3, 7, 10-12" is three).
const MAX_RANGES: usize = 64;

impl Printer {
    /// Windows' own print dialog, everything in it: the printer and its
    /// preferences, copies, and All / Current page / Pages for a document
    /// of `page_count` pages showing `current` (1-based). `None` when the
    /// reader cancels.
    pub fn choose_pages(
        owner: isize,
        page_count: u32,
        current: u32,
    ) -> Result<Option<(Printer, Chosen)>, String> {
        on_dialog_thread(move || Self::choose_pages_here(owner, page_count, current))
    }

    fn choose_pages_here(
        owner: isize,
        page_count: u32,
        current: u32,
    ) -> Result<Option<(Printer, Chosen)>, String> {
        let last = page_count.max(1);
        let mut ranges = vec![PRINTPAGERANGE::default(); MAX_RANGES];
        ranges[0] = PRINTPAGERANGE {
            nFromPage: current.clamp(1, last),
            nToPage: current.clamp(1, last),
        };
        let mut pd = PRINTDLGEXW {
            lStructSize: std::mem::size_of::<PRINTDLGEXW>() as u32,
            hwndOwner: HWND(owner as *mut core::ffi::c_void),
            Flags: PD_RETURNDC | PD_NOSELECTION | PD_USEDEVMODECOPIESANDCOLLATE,
            nPageRanges: 0,
            nMaxPageRanges: MAX_RANGES as u32,
            lpPageRanges: ranges.as_mut_ptr(),
            nMinPage: 1,
            nMaxPage: last,
            nCopies: 1,
            nStartPage: START_PAGE_GENERAL,
            ..Default::default()
        };
        // SAFETY: `pd` is a fully initialised PRINTDLGEXW of the size it
        // states, and `ranges` outlives the call with room for
        // `nMaxPageRanges` entries; the dialog fills in handles freed below.
        let result = unsafe { PrintDlgExW(&mut pd) };
        let Some(printer) = dialog_printer(&pd, result)? else {
            return Ok(None);
        };
        let chosen = if pd.Flags.contains(PD_PAGENUMS) {
            let n = (pd.nPageRanges as usize).min(MAX_RANGES);
            Chosen::Ranges(
                ranges[..n]
                    .iter()
                    .map(|r| (r.nFromPage.min(r.nToPage), r.nFromPage.max(r.nToPage)))
                    .collect(),
            )
        } else if pd.Flags.contains(PD_CURRENTPAGE) {
            Chosen::Current
        } else {
            Chosen::All
        };
        Ok(Some((printer, chosen)))
    }

    /// Show the print dialog over `owner` (a window handle, or 0). `None`
    /// when the reader cancels.
    pub fn choose(owner: isize, copies: u32) -> Result<Option<Printer>, String> {
        on_dialog_thread(move || Self::choose_here(owner, copies))
    }

    fn choose_here(owner: isize, copies: u32) -> Result<Option<Printer>, String> {
        let mut pd = PRINTDLGEXW {
            lStructSize: std::mem::size_of::<PRINTDLGEXW>() as u32,
            hwndOwner: HWND(owner as *mut core::ffi::c_void),
            Flags: PD_RETURNDC
                | PD_NOPAGENUMS
                | PD_NOSELECTION
                | PD_NOCURRENTPAGE
                | PD_USEDEVMODECOPIESANDCOLLATE,
            nCopies: copies.max(1),
            nStartPage: START_PAGE_GENERAL,
            ..Default::default()
        };
        // SAFETY: `pd` is a fully initialised PRINTDLGEXW of the size it
        // states; the dialog fills in the handles we free below.
        let result = unsafe { PrintDlgExW(&mut pd) };
        dialog_printer(&pd, result)
    }

    /// A printer by name, without the dialog (tests, and `kitab --print`).
    pub fn named(name: &str) -> Result<Printer, String> {
        let mode = DeviceMode::default_for(name)?;
        // SAFETY: plain strings and a validated complete DEVMODE; no job is active.
        let dc = unsafe {
            CreateDCW(
                &HSTRING::from("WINSPOOL"),
                &HSTRING::from(name),
                PCWSTR::null(),
                Some(mode.ptr()),
            )
        };
        if dc.is_invalid() {
            return Err(format!("no printer called {name}"));
        }
        Ok(Printer {
            dc,
            name: name.to_owned(),
            mode,
            started: false,
        })
    }

    /// The printer's name, as selected in Windows or passed to `named`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The printer Windows prints to by default.
    pub fn default_printer() -> Result<Printer, String> {
        let mut len = 0u32;
        // SAFETY: the first call asks for the buffer size only.
        let _ = unsafe { windows::Win32::Graphics::Printing::GetDefaultPrinterW(None, &mut len) };
        if len == 0 {
            return Err("there is no default printer".into());
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: `buf` holds `len` UTF-16 units, as the call was told.
        let ok = unsafe {
            windows::Win32::Graphics::Printing::GetDefaultPrinterW(
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &mut len,
            )
        };
        if !ok.as_bool() {
            return Err("there is no default printer".into());
        }
        let name = String::from_utf16_lossy(&buf[..(len as usize).saturating_sub(1)]);
        Self::named(&name)
    }

    /// The printable area and resolution.
    pub fn paper(&self) -> Paper {
        // SAFETY: device-capability reads on a live DC.
        let cap = |i| unsafe { GetDeviceCaps(Some(self.dc), i) } as f32;
        Paper {
            width_px: cap(HORZRES),
            height_px: cap(VERTRES),
            dpi_x: cap(LOGPIXELSX).max(72.0),
            dpi_y: cap(LOGPIXELSY).max(72.0),
        }
    }

    /// Physical sheet and the driver's imageable rectangle, in points. The
    /// full-paper origin is deliberately distinct from GDI's printable origin.
    pub fn geometry(&self) -> Result<crate::layout::PaperGeometry, String> {
        let cap = |i| unsafe { GetDeviceCaps(Some(self.dc), i) } as f32;
        let dx = cap(LOGPIXELSX);
        let dy = cap(LOGPIXELSY);
        let width = cap(PHYSICALWIDTH);
        let height = cap(PHYSICALHEIGHT);
        if dx <= 0.0 || dy <= 0.0 || width <= 0.0 || height <= 0.0 {
            return Err("The printer did not report a valid paper size.".into());
        }
        Ok(crate::layout::PaperGeometry {
            width_pt: width * 72.0 / dx,
            height_pt: height * 72.0 / dy,
            printable: crate::layout::Rect {
                x: cap(PHYSICALOFFSETX) * 72.0 / dx,
                y: cap(PHYSICALOFFSETY) * 72.0 / dy,
                w: cap(HORZRES) * 72.0 / dx,
                h: cap(VERTRES) * 72.0 / dy,
            },
        })
    }

    /// Change only this DC's orientation, retaining paper, copies, duplex and
    /// private driver settings. No system-wide printer preference is written.
    pub fn set_landscape(
        &mut self,
        landscape: bool,
    ) -> Result<crate::layout::PaperGeometry, String> {
        if self.started {
            return Err("Paper orientation cannot change during a print job.".into());
        }
        let paper = self.geometry()?;
        if (paper.width_pt > paper.height_pt) == landscape {
            return Ok(paper);
        }
        let printer = OpenDevice::new(&self.name)?;
        let name = HSTRING::from(self.name.as_str());
        let mut input = self.mode.clone();
        // SAFETY: the mode is validated and uniquely borrowed; a printer uses
        // the dmOrientation member of the DEVMODE union.
        unsafe {
            let mode = &mut *input.ptr_mut();
            mode.dmFields |= DM_ORIENTATION;
            mode.Anonymous1.Anonymous1.dmOrientation = if landscape {
                DMORIENT_LANDSCAPE as i16
            } else {
                DMORIENT_PORTRAIT as i16
            };
        }
        let mut output = input.clone();
        // SAFETY: separate, complete input/output buffers of the driver's size.
        let result = unsafe {
            DocumentPropertiesW(
                None,
                printer.0,
                &name,
                Some(output.ptr_mut()),
                Some(input.ptr()),
                (DM_IN_BUFFER | DM_OUT_BUFFER).0,
            )
        };
        if result != 1 {
            return Err("The printer refused the paper orientation.".into());
        }
        output.validate()?;
        // SAFETY: the DC is exclusively owned, between jobs; ResetDC updates
        // that same DC and never changes the system's saved defaults.
        let dc = unsafe { ResetDCW(self.dc, output.ptr()) };
        if dc.is_invalid() {
            return Err("The printer could not change paper orientation.".into());
        }
        self.dc = dc;
        self.mode = output;
        let paper = self.geometry()?;
        if (paper.width_pt > paper.height_pt) != landscape && paper.width_pt != paper.height_pt {
            return Err("The printer did not apply the requested paper orientation.".into());
        }
        Ok(paper)
    }

    /// Begin a physical sheet. All its bands belong to this one StartPage.
    pub fn start_sheet(&mut self) -> Result<(), String> {
        if !self.started || unsafe { StartPage(self.dc) } <= 0 {
            return Err("The printer refused a sheet.".into());
        }
        Ok(())
    }

    /// Output a bounded, top-down BGRA band of the full physical paper. Integer
    /// boundaries are derived from absolute rows, so adjacent bands never leave gaps.
    pub fn sheet_band(
        &mut self,
        bgra: &[u8],
        width: u32,
        height: u32,
        row: u32,
        full_height: u32,
    ) -> Result<(), String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or("Print band is too large.")?;
        if width == 0
            || height == 0
            || full_height == 0
            || row.checked_add(height).is_none_or(|n| n > full_height)
            || bgra.len() != expected
            || expected > 128 * 1024 * 1024
        {
            return Err("Invalid print band.".into());
        }
        let cap = |i| unsafe { GetDeviceCaps(Some(self.dc), i) };
        let paper_w = cap(PHYSICALWIDTH);
        let paper_h = cap(PHYSICALHEIGHT);
        let x = -cap(PHYSICALOFFSETX);
        let y0 = ((u64::from(row) * paper_h as u64 + u64::from(full_height) / 2)
            / u64::from(full_height)) as i32;
        let y1 = ((u64::from(row + height) * paper_h as u64 + u64::from(full_height) / 2)
            / u64::from(full_height)) as i32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: i32::try_from(width).map_err(|_| "Print band is too wide.")?,
                biHeight: -i32::try_from(height).map_err(|_| "Print band is too high.")?,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: our live HDC is used on this one job worker, and the byte
        // buffer's exact length and all dimensions were checked above.
        let drawn = unsafe {
            SetStretchBltMode(self.dc, HALFTONE);
            StretchDIBits(
                self.dc,
                x,
                y0 - cap(PHYSICALOFFSETY),
                paper_w,
                y1 - y0,
                0,
                0,
                width as i32,
                height as i32,
                Some(bgra.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if drawn == 0 || drawn == -1 {
            return Err("The printer could not accept a print band.".into());
        }
        Ok(())
    }

    pub fn finish_sheet(&mut self) -> Result<(), String> {
        if unsafe { EndPage(self.dc) } <= 0 {
            return Err("The printer did not finish the sheet.".into());
        }
        Ok(())
    }

    /// Start the job, named `title` in the print queue. `to_file` sends a
    /// driver's output to a file instead (Microsoft Print to PDF in tests).
    pub fn begin(&mut self, title: &str, to_file: Option<&Path>) -> Result<(), String> {
        let name = HSTRING::from(title);
        let out = to_file.map(|p| HSTRING::from(p.as_os_str()));
        let info = DOCINFOW {
            cbSize: std::mem::size_of::<DOCINFOW>() as i32,
            lpszDocName: PCWSTR(name.as_ptr()),
            lpszOutput: out.as_ref().map_or(PCWSTR::null(), |o| PCWSTR(o.as_ptr())),
            ..Default::default()
        };
        // SAFETY: the strings outlive the call; a job id <= 0 is an error.
        let job = unsafe { StartDocW(self.dc, &info) };
        if job <= 0 {
            return Err("the printer didn't start the job".into());
        }
        self.started = true;
        Ok(())
    }

    /// Print one page: `bgra` is `w` × `h` pixels, drawn at `at`.
    pub fn page(&mut self, bgra: &[u8], w: u32, h: u32, at: Placement) -> Result<(), String> {
        if bgra.len() < (w as usize) * (h as usize) * 4 || w == 0 || h == 0 {
            return Err("a page image is the wrong size".into());
        }
        let header = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            // Negative: rows run top to bottom, as MuPDF draws them.
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let info = BITMAPINFO {
            bmiHeader: header,
            ..Default::default()
        };
        // SAFETY: page bracket and one blit on a live DC; `bgra` holds
        // w*h*4 bytes (checked above) as the header describes.
        unsafe {
            if StartPage(self.dc) <= 0 {
                return Err("the printer refused a page".into());
            }
            SetStretchBltMode(self.dc, HALFTONE);
            let drawn = StretchDIBits(
                self.dc,
                at.x.round() as i32,
                at.y.round() as i32,
                at.w.round() as i32,
                at.h.round() as i32,
                0,
                0,
                w as i32,
                h as i32,
                Some(bgra.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            if EndPage(self.dc) <= 0 || drawn == 0 {
                return Err("the printer couldn't take a page".into());
            }
        }
        Ok(())
    }

    /// Finish the job: the printer gets it now.
    pub fn end(&mut self) -> Result<(), String> {
        // SAFETY: ends the job started in `begin` on this DC.
        if unsafe { EndDoc(self.dc) } <= 0 {
            return Err("the printer didn't finish the job".into());
        }
        self.started = false;
        Ok(())
    }

    /// Throw the job away (cancelled, or a page failed).
    pub fn abort(&mut self) {
        if self.started {
            self.started = false;
            // SAFETY: aborts the job started on this DC.
            let _ = unsafe { AbortDoc(self.dc) };
        }
    }
}

impl Drop for Printer {
    fn drop(&mut self) {
        self.abort();
        // SAFETY: the DC is ours (from the dialog or CreateDC) and dropped once.
        let _ = unsafe { DeleteDC(self.dc) };
    }
}

/// Consume the dialog's handles, keeping the DC only for a valid printer.
fn dialog_printer(
    pd: &PRINTDLGEXW,
    result: windows::core::Result<()>,
) -> Result<Option<Printer>, String> {
    let printer = result
        .map_err(|e| format!("the print dialog failed: {e}"))
        .and_then(|()| {
            if pd.dwResultAction != PD_RESULT_PRINT {
                return Ok(None);
            }
            if pd.hDC.is_invalid() {
                return Err("the printer gave no device to draw on".into());
            }
            Ok(Some(Printer {
                dc: pd.hDC,
                name: printer_name(pd.hDevNames)?,
                mode: DeviceMode::from_global(pd.hDevMode)?,
                started: false,
            }))
        });
    free(pd.hDevMode);
    free(pd.hDevNames);
    if !matches!(&printer, Ok(Some(_))) && !pd.hDC.is_invalid() {
        // SAFETY: the dialog returned this DC and no Printer took ownership.
        let _ = unsafe { DeleteDC(pd.hDC) };
    }
    printer
}

fn printer_name(h: HGLOBAL) -> Result<String, String> {
    if h.is_invalid() {
        return Err("the printer gave no name".into());
    }
    // SAFETY: the dialog owns a live global allocation until it is freed above.
    let size = unsafe { GlobalSize(h) };
    if size < std::mem::size_of::<DEVNAMES>() || size > isize::MAX as usize {
        return Err("the printer returned invalid name data".into());
    }
    // SAFETY: lock the live allocation before reading any of its contents.
    let ptr = unsafe { GlobalLock(h) };
    if ptr.is_null() {
        return Err("the printer name could not be read".into());
    }
    let name = (|| -> Result<String, String> {
        // SAFETY: the size covers DEVNAMES; the lock stays held throughout.
        let names = unsafe { ptr.cast::<DEVNAMES>().read_unaligned() };
        // SAFETY: GlobalLock returns aligned memory and size bounds the slice.
        // Any incomplete trailing UTF-16 unit is excluded.
        let units = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), size / 2) };
        // PrintDlgExW's offsets count UTF-16 units from the start of DEVNAMES.
        let offset = usize::from(names.wDeviceOffset);
        if offset < std::mem::size_of::<DEVNAMES>() / 2 {
            return Err("the printer returned an invalid name offset".into());
        }
        let tail = units
            .get(offset..)
            .ok_or("the printer name is out of bounds")?;
        let end = tail
            .iter()
            .position(|&unit| unit == 0)
            .filter(|&end| end > 0)
            .ok_or("the printer name is empty or unterminated")?;
        Ok(String::from_utf16_lossy(&tail[..end]))
    })();
    // SAFETY: exactly one unlock per successful GlobalLock, including errors.
    // Zero is also the normal result when the final lock is released.
    let _ = unsafe { GlobalUnlock(h) };
    name
}

fn free(h: HGLOBAL) {
    if !h.is_invalid() {
        // SAFETY: memory the dialog allocated for us to free.
        let _ = unsafe { windows::Win32::Foundation::GlobalFree(Some(h)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Scale, place};

    /// J4 (PLAN.md §7.3): print three pages, one landscape, to Microsoft
    /// Print to PDF and count the pages it wrote. Run by hand: it needs that
    /// printer, which Windows 10 and 11 install by default.
    #[test]
    #[ignore = "needs the Microsoft Print to PDF printer; run by hand"]
    fn print_to_pdf_writes_every_page() {
        let out = std::env::temp_dir().join(format!("kitab-print-{}.pdf", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let mut p = Printer::named("Microsoft Print to PDF").expect("printer");
        let paper = p.paper();
        assert!(paper.width_px > 0.0 && paper.dpi_x >= 72.0);
        p.begin("Kitab print test", Some(&out)).expect("begin");
        for (w, h) in [(595.0, 842.0), (842.0, 595.0), (420.0, 595.0)] {
            let at = place(w, h, paper, Scale::Fit, true);
            let (pw, ph) = ((w * 0.5) as u32, (h * 0.5) as u32);
            let mut px = vec![255u8; (pw * ph * 4) as usize];
            // A dark band so the page has ink.
            for row in 0..ph / 10 {
                for col in 0..pw {
                    let i = ((row * pw + col) * 4) as usize;
                    px[i..i + 3].copy_from_slice(&[40, 40, 40]);
                }
            }
            p.page(&px, pw, ph, at).expect("page");
        }
        p.end().expect("end");
        drop(p);
        let bytes = std::fs::read(&out).expect("the PDF was written");
        assert!(bytes.starts_with(b"%PDF"));
        // The page tree's count: "/Count 3", however the driver spaces it.
        let text = String::from_utf8_lossy(&bytes);
        let count = text
            .split("/Count")
            .skip(1)
            .filter_map(|rest| {
                rest.trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .next()
            })
            .filter_map(|n| n.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        if std::env::var_os("KITAB_KEEP_PRINT").is_some() {
            eprintln!("kept {}", out.display());
        } else {
            let _ = std::fs::remove_file(&out);
        }
        assert_eq!(count, 3, "pages in the printed PDF");
    }
}

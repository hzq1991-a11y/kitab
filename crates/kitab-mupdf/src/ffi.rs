// SPDX-License-Identifier: AGPL-3.0-or-later

//! The few raw MuPDF calls the safe `mupdf` crate does not offer.
//!
//! The crate keeps its `fz_context` and `fz_document` pointers `pub(crate)`.
//! It derives `Debug` for both wrappers, which prints exactly
//! `Context { inner: 0xâ€¦ }` and `Document { inner: 0xâ€¦ }`. We read the pointer
//! back from that output, strictly: anything else (a crate upgrade that changes
//! the struct) parses to `None` and the caller falls back to a safe default.
//! `debug_format_is_understood` in the tests fails loudly if that happens.
//!
//! Raw calls below cannot throw; writer finalization is the sole exception and
//! is isolated inside `writer_close.c`'s `fz_try` boundary. A MuPDF exception must
//! never `longjmp` across Rust frames.

#![allow(unsafe_code)]

use mupdf::{Context, Document};
use mupdf_sys::{
    fz_context, fz_document, fz_has_permission, fz_permission, fz_shrink_store, pdf_specifics,
    pdf_was_repaired,
};

/// Parse `"<name> { inner: 0x<hex> }"` into the pointer value.
fn parse_inner(debug: &str, name: &str) -> Option<usize> {
    let rest = debug.strip_prefix(name)?.strip_prefix(" { inner: 0x")?;
    let hex = rest.strip_suffix(" }")?;
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = usize::from_str_radix(hex, 16).ok()?;
    (value != 0).then_some(value)
}

/// This thread's MuPDF context (the crate's thread-local clone of the base context).
pub(crate) fn context_ptr() -> Option<*mut fz_context> {
    let ctx = Context::get();
    parse_inner(&format!("{ctx:?}"), "Context").map(|p| p as *mut fz_context)
}

/// Resolve the writer pointer without assuming Rust's private memory layout.
/// The exact Debug shape is pinned by a regression test, as for Context above.
pub(crate) fn writer_addr(writer: &mupdf::DocumentWriter) -> Option<usize> {
    parse_inner(&format!("{writer:?}"), "DocumentWriter")
}

unsafe extern "C" {
    fn kitab_close_writer(
        ctx: *mut fz_context,
        writer: *mut mupdf_sys::fz_document_writer,
        error: *mut std::ffi::c_char,
        capacity: usize,
    ) -> i32;
}

/// Explicitly close under a C fz_try boundary, then release exactly once.
pub(crate) fn finish_writer(ctx: *mut fz_context, writer: usize) -> Result<(), String> {
    let mut error = [0u8; 1024];
    // SAFETY: SafeWriter uniquely owns this writer and its creation context.
    let ok = unsafe {
        kitab_close_writer(
            ctx,
            writer as *mut _,
            error.as_mut_ptr().cast(),
            error.len(),
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        let len = error.iter().position(|&b| b == 0).unwrap_or(error.len());
        Err(format!(
            "could not finish vector PDF: {}",
            String::from_utf8_lossy(&error[..len])
        ))
    }
}

/// Abort a writer. MuPDF's drop releases resources without close/save.
pub(crate) fn abort_writer(ctx: *mut fz_context, writer: usize) {
    // SAFETY: SafeWriter uniquely owns this writer; fz_drop_document_writer cannot throw.
    unsafe { mupdf_sys::fz_drop_document_writer(ctx, writer as *mut _) };
}

/// The raw `fz_device` behind a `mupdf::Device`. `Device`'s derived Debug
/// prints `Device { dev: 0x…, list: 0x… }`; a change in that shape parses to
/// `None` and `debug_format_is_understood` in the tests fails loudly.
fn device_addr(device: &mupdf::Device) -> Option<usize> {
    let debug = format!("{device:?}");
    let rest = debug.strip_prefix("Device { dev: 0x")?;
    let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if hex.is_empty() {
        return None;
    }
    let value = usize::from_str_radix(&hex, 16).ok()?;
    (value != 0).then_some(value)
}

unsafe extern "C" {
    fn kitab_close_device(
        ctx: *mut fz_context,
        dev: *mut mupdf_sys::fz_device,
        error: *mut std::ffi::c_char,
        capacity: usize,
    ) -> i32;
}

/// Close a device under a C `fz_try`, turning a close error into a value.
///
/// The `mupdf` crate's `Device::drop` calls `fz_close_device` with no handler.
/// That throws when a render was interrupted with items left on a draw
/// device's stack, and an uncaught MuPDF error exits the whole process
/// (`error.c`: `exit(EXIT_FAILURE)`), which is the rapid zoom/annotation
/// crash. Call this before dropping such a device; `fz_close_device`'s always
/// block clears the close hook, so the later drop's call is a harmless no-op.
pub(crate) fn close_device(device: &mupdf::Device) -> Result<(), String> {
    let ctx = context_ptr().ok_or("MuPDF context unavailable")?;
    let dev = device_addr(device).ok_or("MuPDF device pointer unavailable")?;
    let mut error = [0u8; 1024];
    // SAFETY: ctx is this thread's live context and the device is alive and
    // borrowed for the whole call. The C side catches every MuPDF error.
    let ok = unsafe {
        kitab_close_device(
            ctx,
            dev as *mut mupdf_sys::fz_device,
            error.as_mut_ptr().cast(),
            error.len(),
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        let len = error.iter().position(|&b| b == 0).unwrap_or(error.len());
        Err(format!(
            "could not close the drawing device: {}",
            String::from_utf8_lossy(&error[..len])
        ))
    }
}

/// A cookie's `fz_cookie` address, to abort its render from another thread
/// (`abort.rs`).
pub(crate) fn cookie_addr(cookie: &mupdf::Cookie) -> Option<usize> {
    parse_inner(&format!("{cookie:?}"), "Cookie")
}

fn document_ptr(doc: &Document) -> Option<*mut fz_document> {
    parse_inner(&format!("{doc:?}"), "Document").map(|p| p as *mut fz_document)
}

/// What the document allows, by MuPDF's own rules (an owner-password unlock
/// grants everything). `None` if the pointers could not be read.
pub(crate) fn permissions(doc: &Document) -> Option<kitab_core::Permissions> {
    let ctx = context_ptr()?;
    let raw = document_ptr(doc)?;
    let has = |p: fz_permission| {
        // SAFETY: `ctx` is this thread's live context, `raw` is the live document
        // borrowed through `doc` for the whole call, and `fz_has_permission` only
        // reads the security handler's flags; it never throws.
        unsafe { fz_has_permission(ctx, raw, p) != 0 }
    };
    Some(kitab_core::Permissions {
        print: has(mupdf_sys::FZ_PERMISSION_PRINT),
        copy: has(mupdf_sys::FZ_PERMISSION_COPY),
        annotate: has(mupdf_sys::FZ_PERMISSION_ANNOTATE),
        fill_forms: has(mupdf_sys::FZ_PERMISSION_FORM),
        modify: has(mupdf_sys::FZ_PERMISSION_EDIT),
        assemble: has(mupdf_sys::FZ_PERMISSION_ASSEMBLE),
    })
}

/// Whether MuPDF had to repair the file's cross-reference table to open it.
pub(crate) fn was_repaired(doc: &Document) -> Option<bool> {
    let ctx = context_ptr()?;
    let raw = document_ptr(doc)?;
    // SAFETY: as above; `pdf_specifics` returns the same object viewed as a
    // `pdf_document`, or null for other formats, and does not throw.
    let pdf = unsafe { pdf_specifics(ctx, raw) };
    if pdf.is_null() {
        return Some(false);
    }
    // SAFETY: `pdf` is non-null and owned by `doc`; `pdf_was_repaired` reads one field.
    Some(unsafe { pdf_was_repaired(ctx, pdf) } != 0)
}

/// Evict MuPDF's resource store (fonts, images, decoded objects) down to
/// `percent` % of its maximum. The store is shared by every context cloned
/// from the base one, so one call covers all workers. Returns false if the
/// context pointer could not be read.
pub(crate) fn shrink_store(percent: u32) -> bool {
    let Some(ctx) = context_ptr() else {
        return false;
    };
    // SAFETY: `ctx` is this thread's live context. `fz_shrink_store` takes the
    // store's own lock, drops unreferenced items and never throws.
    unsafe { fz_shrink_store(ctx, percent.min(100)) };
    true
}

/// A character's Unicode script (`UCDN_SCRIPT_*`), from MuPDF's own table.
pub(crate) fn script_of(c: char) -> u32 {
    // SAFETY: `ucdn_get_script` is a pure table lookup on a code point: no
    // context, no allocation, it never throws.
    unsafe { mupdf_sys::ucdn_get_script(c as u32) as u32 }
}

/// Mark `obj` clean, so MuPDF doesn't take a change Kitab made to it (an
/// appearance it drew itself, `script_ap.rs`) as a reason to draw the
/// annotation again. False if the pointers could not be read.
pub(crate) fn clean_obj(obj: &mupdf::pdf::PdfObject) -> bool {
    let (Some(ctx), Some(raw)) = (context_ptr(), parse_inner(&format!("{obj:?}"), "PdfObject"))
    else {
        return false;
    };
    // SAFETY: `ctx` is this thread's live context and `raw` the live object
    // borrowed through `obj`; `pdf_clean_obj` clears one flag and never throws.
    unsafe { mupdf_sys::pdf_clean_obj(ctx, raw as *mut mupdf_sys::pdf_obj) };
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_abort_does_not_save_and_close_errors_stay_in_c() {
        unsafe extern "C" {
            fn kitab_test_close_writer_failure(
                ctx: *mut fz_context,
                writer: *mut mupdf_sys::fz_document_writer,
                error: *mut std::ffi::c_char,
                capacity: usize,
            ) -> i32;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let context = context_ptr().expect("context Debug contract");
        let make = |name: &str| {
            let path = dir.path().join(name);
            let mut writer = std::mem::ManuallyDrop::new(
                mupdf::DocumentWriter::new(path.to_str().expect("utf8"), "pdf", "compress")
                    .expect("writer"),
            );
            let raw = writer_addr(&writer).expect("DocumentWriter Debug contract");
            let device = writer
                .begin_page(mupdf::Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 40.0,
                    y1: 40.0,
                })
                .expect("page");
            writer.end_page(device).expect("end");
            (path, raw)
        };
        let (aborted, raw) = make("cancelled.pdf");
        abort_writer(context, raw);
        assert_eq!(
            std::fs::metadata(&aborted)
                .expect("empty staging file")
                .len(),
            0,
            "abort must not save accumulated pages"
        );
        let (failed, raw) = make("failed.pdf");
        let mut error = [0u8; 1024];
        // SAFETY: this test owns the live writer; C catches the injected exception and drops it.
        let result = unsafe {
            kitab_test_close_writer_failure(
                context,
                raw as *mut _,
                error.as_mut_ptr().cast(),
                error.len(),
            )
        };
        assert_eq!(result, 0);
        assert!(String::from_utf8_lossy(&error).contains("injected vector PDF close failure"));
        assert_eq!(
            std::fs::metadata(&failed)
                .expect("empty failed staging")
                .len(),
            0
        );
        // A subsequent close still succeeds in this process and thread/context.
        let (saved, raw) = make("saved.pdf");
        finish_writer(context, raw).expect("safe close after exception");
        assert!(saved.exists());
    }

    /// A page run cut short by a cancellation cookie leaves items on the draw
    /// device. Closing that device raises a MuPDF error; it must come back as
    /// a value and the following Device::drop must not exit the process (the
    /// rapid-zoom crash). Before `close_device`, the drop's unguarded
    /// fz_close_device made MuPDF call exit(EXIT_FAILURE).
    #[test]
    fn closing_a_draw_device_with_items_on_its_stack_is_an_error_not_an_exit() {
        let pixmap = mupdf::Pixmap::new_with_w_h(&mupdf::Colorspace::device_rgb(), 8, 8, false)
            .expect("a pixmap");
        let device = mupdf::Device::from_pixmap(&pixmap).expect("a draw device");
        let mut path = mupdf::Path::new().expect("a path");
        path.rect(0.0, 0.0, 4.0, 4.0).expect("a rectangle");
        device
            .clip_path(&path, false, &mupdf::Matrix::IDENTITY)
            .expect("a clip with no matching pop");
        let error = close_device(&device).expect_err("unbalanced stack must fail the close");
        assert!(
            error.contains("items left on stack in draw device"),
            "unexpected close error: {error}"
        );
        // The explicit close disabled the device's close hook: this drop is safe.
        drop(device);
    }

    #[test]
    fn parses_only_the_exact_shape() {
        assert_eq!(
            parse_inner("Context { inner: 0x1f00 }", "Context"),
            Some(0x1f00)
        );
        assert_eq!(parse_inner("Context { inner: 0x0 }", "Context"), None);
        assert_eq!(
            parse_inner("Context { inner: 0x1f00, x: 1 }", "Context"),
            None
        );
        assert_eq!(parse_inner("Document { inner: 0x1f00 }", "Context"), None);
        assert_eq!(parse_inner("Context { inner: 1f00 }", "Context"), None);
    }

    /// Fails if a `mupdf` upgrade changes the `Debug` shape we rely on.
    #[test]
    fn debug_format_is_understood() {
        assert!(context_ptr().is_some(), "{:?}", Context::get());
        let cookie = mupdf::Cookie::new().expect("a cookie");
        assert!(cookie_addr(&cookie).is_some(), "{cookie:?}");
        let pixmap = mupdf::Pixmap::new_with_w_h(&mupdf::Colorspace::device_rgb(), 1, 1, false)
            .expect("a pixmap");
        let device = mupdf::Device::from_pixmap(&pixmap).expect("a draw device");
        assert!(device_addr(&device).is_some(), "{device:?}");
        let obj = mupdf::pdf::PdfObject::new_int(1).expect("an object");
        assert!(
            parse_inner(&format!("{obj:?}"), "PdfObject").is_some(),
            "{obj:?}"
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later
//! Real GDI smoke for sheet imposition, without submitting to a physical printer.
//! Run explicitly with `cargo test -p kitab-print --test windows_sheets -- --ignored`.
#![cfg(windows)]

use kitab_print::layout::{PrintMode, PrintSettings};
use kitab_print::raster::PixelRect;
use kitab_print::{PageSize, Printer, layout, print_sheets};
use std::path::PathBuf;

fn page_count(bytes: &[u8]) -> usize {
    String::from_utf8_lossy(bytes)
        .split("/Count")
        .skip(1)
        .filter_map(|rest| {
            rest.trim_start()
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<usize>()
                .ok()
        })
        .max()
        .unwrap_or(0)
}

#[test]
#[ignore = "needs the installed Microsoft Print to PDF driver"]
fn four_layouts_reach_gdi_and_write_every_planned_face() {
    let out = std::env::var_os("KITAB_PRINT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("kitab-sheet-smoke-{}", std::process::id()))
        });
    std::fs::create_dir_all(&out).expect("output directory");
    for (name, mode) in [
        ("size", PrintMode::Size),
        ("nup", PrintMode::Nup),
        ("booklet", PrintMode::Booklet),
        ("poster", PrintMode::Poster),
    ] {
        let mut printer = Printer::named("Microsoft Print to PDF").expect("installed PDF printer");
        assert_eq!(printer.name(), "Microsoft Print to PDF");
        let paper = printer
            .geometry()
            .expect("physical paper and printable rectangle");
        let size = PageSize {
            w: paper.printable.w * 0.6,
            h: paper.printable.h * 0.6,
        };
        let pages: Vec<_> = (0..4).map(|page| (page, size)).collect();
        let settings = PrintSettings {
            mode,
            dpi: 150,
            nup: 4,
            auto_rotate: false,
            border: mode == PrintMode::Nup,
            poster_percent: 200.0,
            overlap_pt: 10.0,
            cut_marks: true,
            labels: true,
            ..Default::default()
        };
        let input = if mode == PrintMode::Poster {
            &pages[..1]
        } else {
            &pages
        };
        let plan = layout::plan(input, paper, &settings).expect("layout");
        let file = out.join(format!("{name}.pdf"));
        let mut completed = Vec::new();
        let count = print_sheets(
            &mut printer,
            &plan,
            &settings,
            "Kitab sheet smoke",
            Some(&file),
            |page, _, _, roi| {
                let colour = [
                    [60, 80, 200, 255],
                    [70, 170, 70, 255],
                    [200, 100, 40, 255],
                    [160, 70, 160, 255],
                ][page as usize % 4];
                let mut pixels = vec![0; roi.w as usize * roi.h as usize * 4];
                for y in 0..roi.h {
                    for x in 0..roi.w {
                        let index = ((y * roi.w + x) * 4) as usize;
                        // Global source rows make band discontinuities visible.
                        let pixel = if (roi.y + y) % 150 < 8 {
                            [0, 0, 0, 255]
                        } else {
                            colour
                        };
                        pixels[index..index + 4].copy_from_slice(&pixel);
                    }
                }
                Ok((pixels, roi.w, roi.h))
            },
            |done, total| completed.push((done, total)),
        )
        .expect("banded GDI output");
        drop(printer);
        let bytes = std::fs::read(&file).expect("fresh PDF output");
        assert!(bytes.starts_with(b"%PDF"));
        assert!(bytes.len() > 1000);
        assert_eq!(count, plan.sheets.len());
        assert_eq!(page_count(&bytes), count, "{name} page tree");
        assert_eq!(completed.last(), Some(&(count, count)));
        eprintln!(
            "{name}: {count} sides, {} bytes, {}",
            bytes.len(),
            file.display()
        );
    }
}

/// A source page a verifier can identify: a 2 px frame around the page and a
/// strip of eight black/light cells holding the 1-based page number in binary.
/// Black, white and grey survive the driver's colour management, unlike hues.
#[allow(clippy::too_many_arguments)]
fn coded_page(page: u32, scale: f32, size: PageSize, roi: PixelRect) -> (Vec<u8>, u32, u32) {
    let width = (size.w * scale).ceil() as u32;
    let height = (size.h * scale).ceil() as u32;
    let (strip_y0, strip_y1) = ((height as f32 * 0.10) as u32, (height as f32 * 0.20) as u32);
    let (strip_x0, strip_x1) = ((width as f32 * 0.10) as u32, (width as f32 * 0.90) as u32);
    let number = page + 1;
    let mut pixels = vec![255u8; roi.w as usize * roi.h as usize * 4];
    for y in 0..roi.h {
        for x in 0..roi.w {
            let (px, py) = ((roi.x + x) as u32, (roi.y + y) as u32);
            let value = if px < 2 || py < 2 || px + 2 >= width || py + 2 >= height {
                0
            } else if (strip_y0..strip_y1).contains(&py) && (strip_x0..strip_x1).contains(&px) {
                let cell = (px - strip_x0) as u64 * 8 / (strip_x1 - strip_x0).max(1) as u64;
                if (number >> (7 - cell)) & 1 == 1 {
                    0
                } else {
                    235
                }
            } else {
                255
            };
            let index = ((y * roi.w + x) * 4) as usize;
            pixels[index..index + 4].copy_from_slice(&[value, value, value, 255]);
        }
    }
    (pixels, roi.w, roi.h)
}

/// Eight pages on landscape paper: the real output must be sideways, and each
/// source page must stay upright with its top edge at the paper's top.
#[test]
#[ignore = "needs the installed Microsoft Print to PDF driver"]
fn booklet_prints_on_landscape_paper_with_upright_pages() {
    let out = std::env::var_os("KITAB_PRINT_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("kitab-booklet-{}", std::process::id()))
        });
    std::fs::create_dir_all(&out).expect("output directory");
    let file = out.join("booklet-landscape.pdf");
    let mut printer = Printer::named("Microsoft Print to PDF").expect("installed PDF printer");
    let portrait = printer.geometry().expect("physical paper");
    assert!(portrait.width_pt < portrait.height_pt);
    let landscape = printer.set_landscape(true).expect("landscape paper");
    assert!(landscape.width_pt > landscape.height_pt);
    // Restoring the dialog's orientation must work, and re-applying must too.
    let restored = printer.set_landscape(false).expect("portrait paper");
    assert!(restored.width_pt < restored.height_pt);
    let landscape = printer.set_landscape(true).expect("landscape again");
    assert!(landscape.width_pt > landscape.height_pt);

    let size = PageSize {
        w: landscape.printable.w * 0.45,
        h: landscape.printable.h * 0.8,
    };
    let pages: Vec<_> = (0..8).map(|page| (page, size)).collect();
    let settings = PrintSettings {
        mode: PrintMode::Booklet,
        dpi: 150,
        ..Default::default()
    };
    let plan = layout::plan(&pages, landscape, &settings).expect("booklet layout");
    assert_eq!(plan.sheets.len(), 4);
    let count = print_sheets(
        &mut printer,
        &plan,
        &settings,
        "Kitab booklet landscape",
        Some(&file),
        move |page, scale, _, roi| Ok(coded_page(page, scale, size, roi)),
        |_, _| {},
    )
    .expect("banded GDI output");
    drop(printer);
    let bytes = std::fs::read(&file).expect("fresh PDF output");
    assert!(bytes.starts_with(b"%PDF"));
    assert_eq!(count, 4);
    assert_eq!(page_count(&bytes), 4, "booklet page tree");
    eprintln!(
        "booklet-landscape: 4 sides, {} bytes, {}",
        bytes.len(),
        file.display()
    );
}

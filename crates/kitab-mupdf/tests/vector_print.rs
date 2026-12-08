// SPDX-License-Identifier: AGPL-3.0-or-later
#![allow(clippy::unwrap_used, clippy::expect_used)]

use kitab_mupdf::Engine;
use kitab_print::{
    PageSize,
    layout::{self, Mark, PaperGeometry, Placement, PrintPlan, PrintSettings, Rect, Sheet},
};
use mupdf::{Colorspace, Matrix, TextPageFlags, pdf::PdfDocument};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

// A self-contained vector fixture: searchable text, a red path, no image object.
#[test]
fn intrinsic_crop_and_rotation_match_source_pixels() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.pdf");
    source(&src, true);
    let engine = Engine::new(1);
    let (doc, _) = engine.open(&src, None).unwrap();
    let original = PdfDocument::open(src.to_str().unwrap()).unwrap();
    let original_page = original.load_page(0).unwrap();
    let before = original_page
        .to_pixmap(&Matrix::IDENTITY, &Colorspace::device_rgb(), false, true)
        .unwrap();
    for rotation in [0, 90] {
        let p = PrintPlan {
            paper: PaperGeometry {
                width_pt: 200.0,
                height_pt: 200.0,
                printable: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: 200.0,
                    h: 200.0,
                },
            },
            sheets: vec![Sheet {
                placements: vec![Placement {
                    page: 0,
                    page_size: PageSize { w: 200.0, h: 200.0 },
                    rotation,
                    scale: 1.0,
                    rect: Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 200.0,
                        h: 200.0,
                    },
                    clip: Rect {
                        x: 0.0,
                        y: 0.0,
                        w: 200.0,
                        h: 200.0,
                    },
                }],
                marks: vec![],
            }],
        };
        let out = dir.path().join(format!("rotate-{rotation}.pdf"));
        assert!(
            engine
                .export_print_pdf_when(doc, p, false, out.clone(), || true)
                .unwrap()
        );
        let pdf = PdfDocument::open(out.to_str().unwrap()).unwrap();
        let page = pdf.load_page(0).unwrap();
        let after = page
            .to_pixmap(&Matrix::IDENTITY, &Colorspace::device_rgb(), false, true)
            .unwrap();
        let mut changed = 0;
        for y in 0..200usize {
            for x in 0..200usize {
                let (dx, dy) = if rotation == 0 { (x, y) } else { (199 - y, x) };
                let a = y * before.stride() as usize + x * 3;
                let b = dy * after.stride() as usize + dx * 3;
                if before.samples()[a..a + 3] != after.samples()[b..b + 3] {
                    changed += 1;
                }
            }
        }
        // PDF re-encoding may change antialiasing at text edges; page geometry
        // and clipping must match over at least 99% of the entire paper.
        assert!(
            changed < 400,
            "rotation={rotation}, changed pixels={changed}"
        );
    }
    engine.close(doc);
}

// A self-contained vector fixture: searchable text, a red path, no image object.
fn source(path: &Path, rotated_crop: bool) {
    let stream = "q 1 0 0 rg 10 20 30 30 re f Q BT /F1 14 Tf 1 0 0 1 20 140 Tm (VECTOR LIVE) Tj ET";
    let box_spec = if rotated_crop {
        "/MediaBox [0 0 240 240] /CropBox [20 20 220 220] /Rotate 90"
    } else {
        "/MediaBox [0 0 200 200]"
    };
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!(
            "<< /Type /Page /Parent 2 0 R {box_spec} /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>"
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = vec![0];
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{obj}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in &offsets[1..] {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    std::fs::write(path, pdf).unwrap();
}

fn plan() -> PrintPlan {
    PrintPlan {
        paper: PaperGeometry {
            width_pt: 300.0,
            height_pt: 280.0,
            printable: Rect {
                x: 0.0,
                y: 0.0,
                w: 300.0,
                h: 280.0,
            },
        },
        sheets: vec![Sheet {
            placements: vec![Placement {
                page: 0,
                page_size: PageSize { w: 200.0, h: 200.0 },
                rotation: 90,
                scale: 1.0,
                rect: Rect {
                    x: 50.0,
                    y: 40.0,
                    w: 200.0,
                    h: 200.0,
                },
                clip: Rect {
                    x: 85.0,
                    y: 40.0,
                    w: 165.0,
                    h: 200.0,
                },
            }],
            marks: vec![
                Mark::Line {
                    from: (20.0, 20.0),
                    to: (180.0, 20.0),
                    width_pt: 2.0,
                },
                Mark::Label {
                    at: (20.0, 250.0),
                    text: "1:1/2,1/2".into(),
                    height_pt: 10.0,
                },
            ],
        }],
    }
}

#[test]
fn vector_text_paths_rotated_clip_and_marks_survive() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.pdf");
    source(&src, false);
    let out = dir.path().join("sheets.pdf");
    let engine = Engine::new(1);
    let (doc, _) = engine.open(&src, None).unwrap();
    assert!(
        engine
            .export_print_pdf_when(doc, plan(), false, out.clone(), || true)
            .unwrap()
    );
    let pdf = PdfDocument::open(out.to_str().unwrap()).unwrap();
    let page = pdf.load_page(0).unwrap();
    let text = page
        .to_text_page(TextPageFlags::empty())
        .unwrap()
        .to_text()
        .unwrap();
    assert!(text.contains("VECTOR LIVE"), "{text:?}");
    let bytes = std::fs::read(&out).unwrap();
    let syntax = String::from_utf8_lossy(&bytes).replace(' ', "");
    assert!(
        !syntax.contains("/Subtype/Image"),
        "vector-only input acquired an image object"
    );
    let pix = page
        .to_pixmap(&Matrix::IDENTITY, &Colorspace::device_rgb(), false, true)
        .unwrap();
    let rgb = |x: usize, y: usize| -> &[u8] {
        let i = y * pix.stride() as usize + x * 3;
        &pix.samples()[i..i + 3]
    };
    assert_eq!(
        rgb(90, 65),
        &[255, 0, 0],
        "clockwise rotation lands the red path here"
    );
    assert_eq!(
        rgb(80, 65),
        &[255, 255, 255],
        "sheet clip removes the left half of the path"
    );
    assert_eq!(rgb(40, 20), &[0, 0, 0], "line mark is drawn as a path");
    assert_eq!(rgb(23, 251), &[0, 0, 0], "poster label is drawn as paths");
    engine.close(doc);
}

#[test]
fn cancellation_preserves_destination_and_removes_staging() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.pdf");
    source(&src, false);
    let out = dir.path().join("sheets.pdf");
    std::fs::write(&out, b"previous bytes").unwrap();
    let engine = Engine::new(1);
    let (doc, _) = engine.open(&src, None).unwrap();
    assert!(
        !engine
            .export_print_pdf_when(doc, plan(), false, out.clone(), || false)
            .unwrap()
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let check = calls.clone();
    let mut p = plan();
    p.sheets = vec![p.sheets[0].clone(); 10];
    assert!(
        !engine
            .export_print_pdf_when(doc, p, false, out.clone(), move || check
                .fetch_add(1, Ordering::SeqCst)
                < 8)
            .unwrap()
    );
    assert!(calls.load(Ordering::SeqCst) >= 8);
    let mut stale = plan();
    stale.sheets[0].placements[0].page_size.w = 199.0;
    stale.sheets[0].placements[0].rect.h = 199.0;
    assert!(
        engine
            .export_print_pdf_when(doc, stale, false, out.clone(), || true)
            .unwrap_err()
            .contains("geometry changed")
    );
    assert_eq!(std::fs::read(&out).unwrap(), b"previous bytes");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        2,
        "no staging directory remains"
    );
    engine.close(doc);
}

#[test]
fn refuses_source_aliases_and_grayscale() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.pdf");
    source(&src, false);
    let before = std::fs::read(&src).unwrap();
    let engine = Engine::new(1);
    let (doc, _) = engine.open(&src, None).unwrap();
    assert!(
        engine
            .export_print_pdf_when(doc, plan(), false, src.clone(), || true)
            .unwrap_err()
            .contains("original")
    );
    let alias = dir.path().join("alias.pdf");
    std::fs::hard_link(&src, &alias).unwrap();
    assert!(
        engine
            .export_print_pdf_when(doc, plan(), false, alias, || true)
            .unwrap_err()
            .contains("original")
    );
    let out = dir.path().join("gray.pdf");
    assert!(
        engine
            .export_print_pdf_when(doc, plan(), true, out.clone(), || true)
            .unwrap_err()
            .contains("grayscale")
    );
    assert!(!out.exists());
    assert_eq!(std::fs::read(&src).unwrap(), before);
    engine.close(doc);
}

#[test]
fn authenticated_owner_and_unsaved_form_state_are_used() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pdf");
    let engine = Engine::new(1);
    let (doc, info) = engine.open(&fixtures.join("03-forms.pdf"), None).unwrap();
    let fields = engine.form_fields(doc, 0).unwrap();
    let field = fields.iter().find(|f| f.name == "full_name").unwrap();
    engine
        .set_field(
            doc,
            kitab_core::FieldEdit {
                page: 0,
                index: field.index,
                value: kitab_core::FieldValue::Text("UNSAVED VECTOR FORM".into()),
            },
        )
        .unwrap();
    let size = info.page_sizes[0];
    let paper = PaperGeometry {
        width_pt: size.w,
        height_pt: size.h,
        printable: Rect {
            x: 0.0,
            y: 0.0,
            w: size.w,
            h: size.h,
        },
    };
    let p = layout::plan(
        &[(
            0,
            PageSize {
                w: size.w,
                h: size.h,
            },
        )],
        paper,
        &PrintSettings::default(),
    )
    .unwrap();
    let out = dir.path().join("form.pdf");
    assert!(
        engine
            .export_print_pdf_when(doc, p, false, out.clone(), || true)
            .unwrap()
    );
    let pdf = PdfDocument::open(out.to_str().unwrap()).unwrap();
    let text = pdf
        .load_page(0)
        .unwrap()
        .to_text_page(TextPageFlags::empty())
        .unwrap()
        .to_text()
        .unwrap();
    assert!(text.contains("UNSAVED VECTOR FORM"), "{text}");
    engine.close(doc);

    let encrypted = fixtures.join("04a-encrypted-password-kitab.pdf");
    assert!(engine.open(&encrypted, None).is_err());
    let (doc, info) = engine.open(&encrypted, Some("kitab")).unwrap();
    let size = info.page_sizes[0];
    let paper = PaperGeometry {
        width_pt: size.w,
        height_pt: size.h,
        printable: Rect {
            x: 0.0,
            y: 0.0,
            w: size.w,
            h: size.h,
        },
    };
    let p = layout::plan(
        &[(
            0,
            PageSize {
                w: size.w,
                h: size.h,
            },
        )],
        paper,
        &PrintSettings::default(),
    )
    .unwrap();
    assert!(
        engine
            .export_print_pdf_when(doc, p, false, dir.path().join("unlocked.pdf"), || true)
            .unwrap()
    );
    engine.close(doc);
}
#[test]
fn planner_modes_and_intrinsic_crop_rotation_export_exact_sheet_counts() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.pdf");
    source(&src, true);
    let engine = Engine::new(1);
    let (doc, _) = engine.open(&src, None).unwrap();
    for mode in [
        layout::PrintMode::Nup,
        layout::PrintMode::Booklet,
        layout::PrintMode::Poster,
    ] {
        let settings = PrintSettings {
            mode,
            poster_percent: 200.0,
            labels: true,
            cut_marks: true,
            border: true,
            ..PrintSettings::default()
        };
        let paper = plan().paper;
        let p = layout::plan(&[(0, PageSize { w: 200.0, h: 200.0 })], paper, &settings).unwrap();
        let count = p.sheets.len();
        let out = dir.path().join(format!("{mode:?}.pdf"));
        assert!(
            engine
                .export_print_pdf_when(doc, p, false, out.clone(), || true)
                .unwrap()
        );
        let pdf = PdfDocument::open(out.to_str().unwrap()).unwrap();
        assert_eq!(pdf.page_count().unwrap() as usize, count);
        let text = pdf
            .load_page(0)
            .unwrap()
            .to_text_page(TextPageFlags::empty())
            .unwrap()
            .to_text()
            .unwrap();
        if mode != layout::PrintMode::Poster {
            assert!(text.contains("VECTOR LIVE"), "{mode:?}: {text:?}");
        }
    }
    engine.close(doc);
}

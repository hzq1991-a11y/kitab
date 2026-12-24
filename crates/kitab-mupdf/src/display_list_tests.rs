// SPDX-License-Identifier: AGPL-3.0-or-later

//! End-to-end private tests inspect cache identity as well as pixels. No env
//! mutation: same-binary fallback is selected per Engine before opening PDFs.
use super::*;
use kitab_core::{FieldEdit, FieldValue, RenderRequest, TilePx};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/pdf")
        .join(name)
}
fn request(page: u32) -> RenderRequest {
    RenderRequest {
        page,
        scale: 1.3,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}
fn engine(enabled: bool) -> Engine {
    let mut engine = Engine::new(4);
    engine.display_lists_enabled = enabled;
    engine
}
fn cached(engine: &Engine, id: DocId, page: u32, revision: u64) -> Arc<doc::RecordedPage> {
    match engine.display_lists.acquire(
        display_lists::Key {
            doc: id,
            page,
            revision,
        },
        || false,
    ) {
        display_lists::Acquired::Ready(list) => list,
        _ => panic!("expected a completed recording"),
    }
}

#[test]
fn display_list_matches_direct_pixels_for_pages_rotations_tiles_and_annotations() {
    let direct = engine(false);
    let lists = engine(true);
    for name in [
        "01-text-outline.pdf",
        "02-mixed-page-sizes.pdf",
        "03-forms.pdf",
        "11-form-two-pages.pdf",
    ] {
        let (a, info) = direct.open(&fixture(name), None).unwrap();
        let (b, _) = lists.open(&fixture(name), None).unwrap();
        for page in 0..info.page_count.min(3) {
            for rotation in [0, 90, 180, 270] {
                for tile in [
                    None,
                    Some(TilePx {
                        x: 13,
                        y: 17,
                        w: 127,
                        h: 139,
                    }),
                ] {
                    let req = RenderRequest {
                        rotation,
                        tile,
                        ..request(page)
                    };
                    let expected = direct.render(a, req).unwrap().unwrap();
                    let actual = lists.render(b, req).unwrap().unwrap();
                    assert_eq!(
                        (actual.width, actual.height),
                        (expected.width, expected.height),
                        "{name} page {page}"
                    );
                    assert_eq!(
                        actual.bgra, expected.bgra,
                        "{name} page {page}, rotation {rotation}, tile {tile:?}"
                    );
                }
            }
        }
        direct.close(a);
        lists.close(b);
    }
}

#[test]
fn generation_reuses_content_but_release_pressure_and_close_evict() {
    let engine = engine(true);
    let (id, _) = engine.open(&fixture("03-forms.pdf"), None).unwrap();
    engine.render(id, request(0)).unwrap().unwrap();
    let first = cached(&engine, id, 0, 0);
    engine.set_generation(id, 4);
    assert!(engine.render(id, request(0)).unwrap().is_none());
    let req = RenderRequest {
        generation: 4,
        ..request(0)
    };
    engine.render(id, req).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &cached(&engine, id, 0, 0)));
    engine.release_helpers(id);
    engine.render(id, req).unwrap().unwrap();
    let second = cached(&engine, id, 0, 0);
    assert!(!Arc::ptr_eq(&first, &second));
    engine.shrink_caches(0);
    engine.render(id, req).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&second, &cached(&engine, id, 0, 0)));
    engine.close(id);
    assert!(matches!(
        engine.display_lists.acquire(
            display_lists::Key {
                doc: id,
                page: 0,
                revision: 0
            },
            || false
        ),
        display_lists::Acquired::Build(_)
    ));
}

#[test]
fn form_mutation_invalidates_both_pages_without_changing_view_generation() {
    let lists = engine(true);
    let direct = engine(false);
    let (id, _) = lists.open(&fixture("11-form-two-pages.pdf"), None).unwrap();
    let (oracle, _) = direct
        .open(&fixture("11-form-two-pages.pdf"), None)
        .unwrap();
    for page in 0..2 {
        lists.render(id, request(page)).unwrap().unwrap();
    }
    let old = cached(&lists, id, 1, 0);
    let before = lists.render(id, request(1)).unwrap().unwrap();
    let field = lists
        .form_fields(id, 0)
        .unwrap()
        .into_iter()
        .find(|f| f.name == "address")
        .expect("fixture's shared address");
    let edit = FieldEdit {
        page: field.page,
        index: field.index,
        value: FieldValue::Text("DisplayList revision".into()),
    };
    lists.set_field(id, edit.clone()).unwrap();
    direct.set_field(oracle, edit).unwrap();
    assert_eq!(lock(&lists.docs)[&id].generation.load(Ordering::Acquire), 0);
    assert_eq!(lock(&lists.docs)[&id].revision.load(Ordering::Acquire), 1);
    for page in 0..2 {
        let actual = lists.render(id, request(page)).unwrap().unwrap();
        let expected = direct.render(oracle, request(page)).unwrap().unwrap();
        assert_eq!(actual.bgra, expected.bgra, "updated page {page}");
    }
    assert_ne!(
        before.bgra,
        lists.render(id, request(1)).unwrap().unwrap().bgra
    );
    assert!(!Arc::ptr_eq(&old, &cached(&lists, id, 1, 1)));
    lists.close(id);
    direct.close(oracle);
}

#[test]
fn cancelled_recording_never_enters_cache_and_retry_records_complete_pixels() {
    let engine = engine(true);
    let (id, _) = engine.open(&fixture("01-text-outline.pdf"), None).unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let counter = calls.clone();
    // Cancel after the job's initial checks; the final check must reject the
    // recording even if MuPDF completes before the 16ms cookie poll fires.
    let bitmap = engine
        .render_when(id, request(0), move || {
            counter.fetch_add(1, Ordering::SeqCst) < 4
        })
        .unwrap();
    assert!(bitmap.is_none());
    assert!(matches!(
        engine.display_lists.acquire(
            display_lists::Key {
                doc: id,
                revision: 0,
                page: 0
            },
            || false
        ),
        display_lists::Acquired::Build(_)
    ));
    assert!(engine.render(id, request(0)).unwrap().is_some());
    let _ = cached(&engine, id, 0, 0);
    engine.close(id);
}

#[test]
fn close_cancels_a_queued_recording_without_publishing() {
    let engine = engine(true);
    let (id, _) = engine.open(&fixture("03-forms.pdf"), None).unwrap();
    let (busy_tx, busy_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (checked_tx, checked_rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let engine_ref = &engine;
        let blocker = scope.spawn(move || {
            engine_ref.with_doc(id, move |_| {
                busy_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
        });
        busy_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let count = Arc::new(AtomicU64::new(0));
        let render = scope.spawn(move || {
            engine_ref.render_when(id, request(0), move || {
                if count.fetch_add(1, Ordering::SeqCst) == 2 {
                    checked_tx.send(()).unwrap();
                }
                true
            })
        });
        checked_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        engine.close(id); // must return while owner is blocked
        release_tx.send(()).unwrap();
        blocker.join().unwrap().unwrap();
        assert!(render.join().unwrap().unwrap().is_none());
    });
    assert!(matches!(
        engine.display_lists.acquire(
            display_lists::Key {
                doc: id,
                revision: 0,
                page: 0
            },
            || false
        ),
        display_lists::Acquired::Build(_)
    ));
}

#[test]
fn print_uses_direct_path_and_parallel_callers_share_one_recording() {
    let engine = engine(true);
    let (id, _) = engine.open(&fixture("03-forms.pdf"), None).unwrap();
    assert!(
        engine
            .render_print_when(id, request(0), || true)
            .unwrap()
            .is_some()
    );
    // Inspecting an absent key creates a ticket; dropping it releases it.
    assert!(matches!(
        engine.display_lists.acquire(
            display_lists::Key {
                doc: id,
                revision: 0,
                page: 0
            },
            || false
        ),
        display_lists::Acquired::Build(_)
    ));
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let barrier = &barrier;
            let engine = &engine;
            scope.spawn(move || {
                barrier.wait();
                assert!(engine.render(id, request(0)).unwrap().is_some());
            });
        }
    });
    let _ = cached(&engine, id, 0, 0);
    assert!(engine.started_threads() <= 4);
    engine.close(id);
}

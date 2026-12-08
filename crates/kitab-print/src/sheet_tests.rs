// SPDX-License-Identifier: AGPL-3.0-or-later

use super::{PageSize, SheetOutput, layout, print_sheets_on, raster};
use layout::{PaperGeometry, PrintMode, PrintPlan, PrintSettings, Rect, Scaling};
use std::cell::Cell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Begin,
    Start(usize),
    Band(usize, u32, u32),
    Finish(usize),
    End,
    Abort,
}

struct Output {
    events: Vec<Event>,
    face: usize,
    wanted: Rc<Cell<bool>>,
    cancel_after: Option<Event>,
    fail_at: Option<Event>,
}

impl Output {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            face: 0,
            wanted: Rc::new(Cell::new(true)),
            cancel_after: None,
            fail_at: None,
        }
    }

    fn record(&mut self, event: Event) -> Result<(), String> {
        self.events.push(event);
        if self.cancel_after == Some(event) {
            self.wanted.set(false);
        }
        if self.fail_at == Some(event) {
            return Err("injected output failure".into());
        }
        Ok(())
    }
}

impl SheetOutput for Output {
    fn begin(&mut self, _: &str, _: Option<&std::path::Path>) -> Result<(), String> {
        self.record(Event::Begin)
    }

    fn start_sheet(&mut self) -> Result<(), String> {
        self.face += 1;
        self.record(Event::Start(self.face))
    }

    fn sheet_band(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        row: u32,
        full_height: u32,
    ) -> Result<(), String> {
        assert_eq!(pixels.len(), width as usize * height as usize * 4);
        assert!(row + height <= full_height);
        self.record(Event::Band(self.face, row, height))
    }

    fn finish_sheet(&mut self) -> Result<(), String> {
        self.record(Event::Finish(self.face))
    }

    fn end(&mut self) -> Result<(), String> {
        self.record(Event::End)
    }

    fn abort(&mut self) {
        self.events.push(Event::Abort);
    }
}

fn paper(height: f32) -> PaperGeometry {
    PaperGeometry {
        width_pt: 24.0,
        height_pt: height,
        printable: Rect {
            x: 0.0,
            y: 0.0,
            w: 24.0,
            h: height,
        },
    }
}

fn settings() -> PrintSettings {
    PrintSettings {
        dpi: 150,
        auto_rotate: false,
        ..Default::default()
    }
}

fn plan(height: f32, settings: &PrintSettings) -> PrintPlan {
    layout::plan(
        &[(0, PageSize { w: 24.0, h: height })],
        paper(height),
        settings,
    )
    .unwrap()
}

fn white(_: u32, _: f32, _: u16, roi: raster::PixelRect) -> Result<(Vec<u8>, u32, u32), String> {
    Ok((vec![255; roi.w as usize * roi.h as usize * 4], roi.w, roi.h))
}

fn assert_cancelled(result: Result<usize, String>, output: &Output) {
    assert!(result.unwrap_err().contains("cancelled"));
    assert_eq!(output.events.last(), Some(&Event::Abort));
    assert!(!output.events.contains(&Event::End));
    assert_eq!(
        output.events.iter().filter(|&&e| e == Event::Abort).count(),
        1
    );
}

#[test]
fn successful_bands_finish_the_sheet_and_job_once() {
    let settings = settings();
    let plan = plan(720.0, &settings);
    let mut output = Output::new();
    let mut progress = Vec::new();
    let count = print_sheets_on(
        &mut output,
        &plan,
        &settings,
        "test",
        None,
        white,
        |done, total| progress.push((done, total)),
        || true,
    )
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(progress, [(1, 1)]);
    assert_eq!(
        output.events,
        [
            Event::Begin,
            Event::Start(1),
            Event::Band(1, 0, 512),
            Event::Band(1, 512, 512),
            Event::Band(1, 1024, 476),
            Event::Finish(1),
            Event::End,
        ]
    );
}

#[test]
fn cancelled_job_never_begins_or_renders() {
    let settings = settings();
    let plan = plan(72.0, &settings);
    let mut output = Output::new();
    let result = print_sheets_on(
        &mut output,
        &plan,
        &settings,
        "test",
        None,
        |_, _, _, _| panic!("cancelled job must not render"),
        |_, _| panic!("cancelled job must not report completion"),
        || false,
    );
    assert_cancelled(result, &output);
    assert_eq!(output.events, [Event::Abort]);
}

#[test]
fn cancellation_after_the_last_render_prevents_its_band_and_end_doc() {
    let settings = settings();
    let plan = plan(72.0, &settings);
    let mut output = Output::new();
    let stop = output.wanted.clone();
    let wanted = output.wanted.clone();
    let result = print_sheets_on(
        &mut output,
        &plan,
        &settings,
        "test",
        None,
        move |page, scale, rotation, roi| {
            let image = white(page, scale, rotation, roi)?;
            stop.set(false);
            Ok(image)
        },
        |_, _| panic!("cancelled sheet must not finish"),
        move || wanted.get(),
    );
    assert_cancelled(result, &output);
    assert_eq!(output.events, [Event::Begin, Event::Start(1), Event::Abort]);
}

#[test]
fn blank_booklet_back_still_checks_cancellation_between_bands() {
    let settings = PrintSettings {
        mode: PrintMode::Booklet,
        ..settings()
    };
    let plan = plan(720.0, &settings);
    assert_eq!(plan.sheets.len(), 2);
    assert!(plan.sheets[1].placements.is_empty());
    let mut output = Output::new();
    output.cancel_after = Some(Event::Band(2, 0, 512));
    let wanted = output.wanted.clone();
    let mut progress = Vec::new();
    let result = print_sheets_on(
        &mut output,
        &plan,
        &settings,
        "test",
        None,
        white,
        |done, total| progress.push((done, total)),
        move || wanted.get(),
    );
    assert_cancelled(result, &output);
    assert_eq!(progress, [(1, 2)]);
    assert!(output.events.contains(&Event::Band(2, 0, 512)));
    assert!(!output.events.contains(&Event::Band(2, 512, 512)));
    assert!(!output.events.contains(&Event::Finish(2)));
}

#[test]
fn blank_footer_bands_do_not_bypass_a_stop_after_source_pixels() {
    let settings = PrintSettings {
        scaling: Scaling::Actual,
        center: false,
        ..settings()
    };
    let plan = layout::plan(
        &[(0, PageSize { w: 24.0, h: 24.0 })],
        paper(720.0),
        &settings,
    )
    .unwrap();
    let mut output = Output::new();
    output.cancel_after = Some(Event::Band(1, 0, 512));
    let wanted = output.wanted.clone();
    let mut renders = 0;
    let result = print_sheets_on(
        &mut output,
        &plan,
        &settings,
        "test",
        None,
        |page, scale, rotation, roi| {
            renders += 1;
            white(page, scale, rotation, roi)
        },
        |_, _| panic!("cancelled sheet must not finish"),
        move || wanted.get(),
    );
    assert_cancelled(result, &output);
    assert_eq!(renders, 1);
    assert_eq!(
        output.events,
        [
            Event::Begin,
            Event::Start(1),
            Event::Band(1, 0, 512),
            Event::Abort,
        ]
    );
}

#[test]
fn cancellation_at_output_boundaries_prevents_the_next_commit() {
    let settings = settings();
    let plan = plan(72.0, &settings);
    for event in [
        Event::Begin,
        Event::Start(1),
        Event::Band(1, 0, 150),
        Event::Finish(1),
    ] {
        let mut output = Output::new();
        output.cancel_after = Some(event);
        let wanted = output.wanted.clone();
        let result = print_sheets_on(
            &mut output,
            &plan,
            &settings,
            "test",
            None,
            white,
            |_, _| {},
            move || wanted.get(),
        );
        assert_cancelled(result, &output);
        assert_eq!(output.events[output.events.len() - 2], event);
    }
}

#[test]
fn device_failures_including_end_doc_abort_the_job() {
    let settings = settings();
    let plan = plan(72.0, &settings);
    for event in [
        Event::Begin,
        Event::Start(1),
        Event::Band(1, 0, 150),
        Event::Finish(1),
        Event::End,
    ] {
        let mut output = Output::new();
        output.fail_at = Some(event);
        let result = print_sheets_on(
            &mut output,
            &plan,
            &settings,
            "test",
            None,
            white,
            |_, _| {},
            || true,
        );
        assert!(result.unwrap_err().contains("injected output failure"));
        assert_eq!(
            output.events[output.events.len() - 2..],
            [event, Event::Abort]
        );
    }
}

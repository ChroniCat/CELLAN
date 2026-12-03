//! Opt-in real-window benchmark. Only the runner's disposable fixture receives events.
use super::{START, SheetApp, egui};
use serde_json::json;
use sheetcore::Value;
use std::{cell::RefCell, path::PathBuf, time::Instant};

const EDITS: usize = 24;
const WHEELS: usize = 120;

thread_local! {
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

#[derive(Default, Debug)]
enum Phase {
    #[default]
    Opening,
    Typing,
    Committing,
    CaptureBefore,
    Hover,
    Scrolling,
    CaptureAfter,
    Done,
}

#[derive(Default)]
struct Probe {
    file: PathBuf,
    rows: u32,
    phase: Phase,
    frames: usize,
    first_swap_ms: f64,
    ready_ms: f64,
    editable_ms: f64,
    sent: Option<Instant>,
    text: Vec<f64>,
    commit: Vec<f64>,
    wheel: Vec<f64>,
    grid_before: Vec<egui::Color32>,
    previous_y: f32,
    previous_target: f32,
    viewport: Option<(egui::Vec2, f32)>,
}

pub fn initialize(paths: &[PathBuf]) -> bool {
    let Ok(rows) = std::env::var("SC_DESKTOP_BENCH_ROWS") else {
        return false;
    };
    let rows: u32 = rows.parse().expect("bad benchmark fixture size");
    assert!(matches!(rows, 5000 | 50000));
    let scratch = PathBuf::from(std::env::var_os("TEMP").unwrap());
    assert!(scratch.is_absolute() && scratch.join("desktop-probe").is_file());
    assert_eq!(
        std::env::var_os("LOCALAPPDATA").unwrap(),
        scratch.join("profile").as_os_str()
    );
    assert!(std::env::var_os("SC_NO_CLOSE_PROMPT").is_some());
    let file = scratch.join("bench.xlsx");
    assert_eq!(paths, &[file.clone()]);
    PROBE.with(|p| {
        p.replace(Some(Probe {
            rows,
            file,
            ..Default::default()
        }))
    });
    true
}

// One call per native root frame, outside egui's potentially repeated layout passes.
// Glow swaps buffers after drawing and before the next hook. This includes scheduling
// latency, and does not measure physical display scan-out or Windows input dispatch.
pub fn on_frame(app: &SheetApp, ctx: &egui::Context, input: &mut egui::RawInput) {
    if input.viewport_id != egui::ViewportId::ROOT {
        return;
    }
    PROBE.with_borrow_mut(|slot| {
        let Some(p) = slot else { return };
        let now = Instant::now();
        input
            .events
            .retain(|e| matches!(e, egui::Event::Screenshot { .. }));
        input.dropped_files.clear();
        input.hovered_files.clear();
        input.modifiers = egui::Modifiers::NONE;
        if matches!(p.phase, Phase::Done) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let result = match p.advance(app, ctx, input, now) {
            Ok(None) => {
                ctx.request_repaint();
                return;
            }
            Ok(Some(metrics)) => json!({"metrics":metrics}),
            Err(reason) => json!({"error":format!("{:?}: {reason}", p.phase)}),
        };
        p.phase = Phase::Done;
        std::fs::write(p.file.with_file_name("desktop.json"), result.to_string())
            .expect("benchmark output");
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    });
}

impl Probe {
    fn advance(
        &mut self,
        app: &SheetApp,
        ctx: &egui::Context,
        input: &mut egui::RawInput,
        now: Instant,
    ) -> Result<Option<serde_json::Value>, &'static str> {
        let elapsed = now.duration_since(*START.get().unwrap()).as_secs_f64() * 1000.;
        if elapsed > 60_000. {
            return Err("desktop timeout");
        }
        self.frames += 1;
        if self.frames == 1 {
            return Ok(None);
        }
        if self.frames == 2 {
            self.first_swap_ms = elapsed;
        }
        let screen = ctx.screen_rect();
        let geometry = (screen.size(), ctx.pixels_per_point());
        if self.viewport.is_some_and(|old| old != geometry) {
            return Err("window resized or DPI changed");
        }
        if input.viewport().minimized == Some(true) {
            return Err("window minimized");
        }
        let latency = self
            .sent
            .map_or(0., |start| now.duration_since(start).as_secs_f64() * 1000.);
        match self.phase {
            Phase::Opening => {
                if app.tasks.open_rx.is_some()
                    || app.tasks.busy
                    || app.show_start
                    || !app.has_open_workbook
                    || app.dialog_modal
                    || app.backstage
                    || app.wb.path.is_none()
                {
                    return Ok(None);
                }
                let sheet = app.wb.sheet(0);
                if !super::single_instance::same_file_path(
                    app.wb.path.as_ref().unwrap(),
                    &self.file,
                ) || sheet.name != "Bench"
                    || sheet.value(0, 0) != Value::Number(1.)
                    || sheet.value(self.rows - 1, 19) != Value::Number((self.rows * 20) as f64)
                {
                    return Err("unexpected workbook or fixture bounds");
                }
                self.viewport = Some(geometry);
                self.ready_ms = elapsed;
                self.type_next(app, input)?;
            }
            Phase::Typing => {
                if app.editing.as_ref().is_none_or(|ed| ed.buf != self.token()) {
                    return Err("text did not reach the grid editor");
                }
                if self.text.is_empty() {
                    self.editable_ms = elapsed
                }
                self.text.push(latency);
                self.phase = Phase::Committing;
                for pressed in [true, false] {
                    input.events.push(egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
            }
            Phase::Committing => {
                if app.editing.is_some()
                    || app.wb.sheet(0).value(self.commit.len() as u32, 0)
                        != Value::Text(self.token().into())
                {
                    return Err("Enter did not commit expected text");
                }
                self.commit.push(latency);
                if self.commit.len() < EDITS {
                    self.type_next(app, input)?;
                } else {
                    self.phase = Phase::CaptureBefore;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::UserData::default(),
                    ));
                }
            }
            Phase::CaptureBefore | Phase::CaptureAfter => {
                // Read only our own framebuffer, outside all timed samples. Never persist pixels.
                let Some(image) = input.events.iter().find_map(|event| match event {
                    egui::Event::Screenshot { image, .. } => Some(image),
                    _ => None,
                }) else {
                    return Ok(None);
                };
                let [width, height] = image.size;
                if width < 100 || height < 100 {
                    return Err("invalid framebuffer size");
                }
                let grid: Vec<_> = image
                    .pixels
                    .chunks_exact(width)
                    .skip(height / 2)
                    .take(height / 4)
                    .flat_map(|line| line[width / 5..width * 4 / 5].iter().copied())
                    .collect();
                if matches!(self.phase, Phase::CaptureBefore) {
                    self.grid_before = grid;
                    self.phase = Phase::Hover;
                    input
                        .events
                        .push(egui::Event::PointerMoved(screen.center()));
                } else {
                    let changed = self
                        .grid_before
                        .iter()
                        .zip(&grid)
                        .filter(|(a, b)| a != b)
                        .count();
                    if self.grid_before.len() != grid.len() || changed < 100 {
                        return Err("scroll did not change the rendered grid");
                    }
                    return Ok(Some(json!({
                        "rows": self.rows, "columns":20, "first_swap_ms":self.first_swap_ms,
                        "grid_ready_ms":self.ready_ms, "editable_ms":self.editable_ms,
                        "text_samples_ms":self.text, "commit_samples_ms":self.commit,
                        "wheel_samples_ms":self.wheel, "final_scroll_y":app.scroll.y,
                        "width_points":geometry.0.x,"height_points":geometry.0.y,
                        "pixels_per_point":geometry.1, "wheel_lines":app.wheel_scroll_lines,
                        "smooth_scroll":app.prefs.smooth_scroll, "changed_grid_pixels":changed
                    })));
                }
            }
            Phase::Hover | Phase::Scrolling => {
                let target = app.scroll_target.unwrap_or(app.scroll).y;
                if matches!(self.phase, Phase::Scrolling) {
                    if app.scroll.y <= self.previous_y || target <= self.previous_target {
                        return Err("wheel event did not advance grid");
                    }
                    self.wheel.push(latency);
                }
                if self.wheel.len() == WHEELS {
                    self.phase = Phase::CaptureAfter;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(
                        egui::UserData::default(),
                    ));
                    return Ok(None);
                }
                self.previous_y = app.scroll.y;
                self.previous_target = target;
                self.phase = Phase::Scrolling;
                input
                    .events
                    .push(egui::Event::PointerMoved(screen.center()));
                input.events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., -50.),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            Phase::Done => unreachable!(),
        }
        self.sent = Some(Instant::now());
        Ok(None)
    }

    fn token(&self) -> String {
        format!("bench{:02}", self.commit.len())
    }

    fn type_next(
        &mut self,
        app: &SheetApp,
        input: &mut egui::RawInput,
    ) -> Result<(), &'static str> {
        if app.sel != (self.commit.len() as u32, 0) {
            return Err("unexpected active cell");
        }
        input.events.push(egui::Event::Text(self.token()));
        self.phase = Phase::Typing;
        Ok(())
    }
}

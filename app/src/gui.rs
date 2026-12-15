//! egui front end: live view plus exposure and focus controls.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Color32, ColorImage, RichText, TextureHandle, TextureOptions};
use sony_ptp::codes::{self, prop};
use sony_ptp::format::format_value;
use sony_ptp::{PropDesc, StepDirection, Value};

use crate::vcam::{self, VcamState, VcamStatus};
use crate::worker::{CameraState, Command, Status, Worker};

pub fn run() -> anyhow::Result<()> {
    let (vcam_writer, vcam_status) = vcam::writer();
    let options = eframe::NativeOptions {
        // Move events also request repaints. Keep the window thread responsive
        // instead of waiting for a refresh on every drag event.
        wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
            present_mode: wgpu::PresentMode::AutoNoVsync,
            ..Default::default()
        },
        viewport: egui::ViewportBuilder::default()
            .with_title("Sony Alpha Webcam")
            .with_inner_size([1340.0, 720.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Sony Alpha Webcam",
        options,
        Box::new(move |cc| {
            install_move_filter(cc);
            let mut visuals = egui::Visuals::dark();
            visuals.widgets.noninteractive.fg_stroke.color = Color32::from_gray(192);
            visuals.panel_fill = Color32::from_rgb(28, 30, 34);
            visuals.selection.bg_fill = Color32::from_rgb(140, 70, 30);
            cc.egui_ctx.set_visuals(visuals);
            // egui's bundled fonts lack the menu path's right arrow on Windows.
            if let Some(root) = std::env::var_os("SystemRoot") {
                let path = std::path::PathBuf::from(root).join("Fonts/seguisym.ttf");
                if let Ok(bytes) = std::fs::read(path) {
                    let mut fonts = egui::FontDefinitions::default();
                    fonts.font_data.insert("symbols".into(), Arc::new(egui::FontData::from_owned(bytes)));
                    fonts.families.entry(egui::FontFamily::Proportional).or_default().push("symbols".into());
                    cc.egui_ctx.set_fonts(fonts);
                }
            }
            let ctx = cc.egui_ctx.clone();
            let listeners: Vec<crate::worker::FrameListener> =
                vec![vcam_writer, Box::new(move |_frame| ctx.request_repaint())];
            Ok(Box::new(App::new(Worker::spawn(listeners), vcam_status)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("GUI failed: {e}"))
}

// winit turns WM_WINDOWPOSCHANGED into Moved, which egui-winit 0.33
// repaints even though DWM can move the existing surface unchanged.
fn install_move_filter(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        WINDOWPOS, WM_NCDESTROY, WM_WINDOWPOSCHANGED,
    };

    unsafe extern "system" fn filter(
        hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, _: usize,
    ) -> LRESULT {
        // SAFETY: Windows supplies a WINDOWPOS for the duration of this message.
        // Keep normal processing for resize, visibility, frame and DPI changes.
        unsafe {
            if msg == WM_WINDOWPOSCHANGED && lp.0 != 0 {
                let flags = (*(lp.0 as *const WINDOWPOS)).flags;
                let other = SWP_NOMOVE | SWP_FRAMECHANGED | SWP_HIDEWINDOW | SWP_SHOWWINDOW;
                if flags.contains(SWP_NOSIZE) && (flags & other).0 == 0 {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
            } else if msg == WM_NCDESTROY {
                let _ = RemoveWindowSubclass(hwnd, Some(filter), id);
            }
            DefSubclassProc(hwnd, msg, wp, lp)
        }
    }

    if let Ok(RawWindowHandle::Win32(handle)) = cc.window_handle().map(|h| h.as_raw()) {
        // Installed on the window's owning thread, with no borrowed callback data.
        let hwnd = HWND(handle.hwnd.get() as *mut _);
        if !unsafe { SetWindowSubclass(hwnd, Some(filter), 1, 0) }.as_bool() {
            tracing::warn!("Could not install window move filter");
        }
    }
}

const ACCENT: Color32 = Color32::from_rgb(255, 161, 85);

fn autofocus_held(response: &egui::Response, was_held: bool) -> bool {
    // egui drops the click target after its click timeout. Only use it to
    // start a half-press, then follow the physical button until release.
    response.ctx.input(|input| {
        input.focused && input.pointer.primary_down()
            && (was_held || (input.pointer.primary_pressed() && response.is_pointer_button_down_on()))
    })
}

#[derive(Default)]
enum Installation {
    #[default]
    Ready,
    Running(crossbeam_channel::Receiver<anyhow::Result<()>>),
    Installed,
    Cancelled,
    Failed(String),
}

struct App {
    worker: Worker,
    vcam: Arc<VcamStatus>,
    installation: Installation,
    had_camera: bool,
    texture: Option<TextureHandle>,
    shown_seq: u64,
    frame_size: [usize; 2],
    af_down: bool,
}

impl App {
    fn new(worker: Worker, vcam: Arc<VcamStatus>) -> Self {
        Self {
            worker,
            vcam,
            installation: Installation::Ready,
            had_camera: false,
            texture: None,
            shown_seq: 0,
            frame_size: [0, 0],
            af_down: false,
        }
    }

    fn vcam_ui(&mut self, ui: &mut egui::Ui) {
        if let Installation::Running(rx) = &self.installation {
            self.installation = match rx.try_recv() {
                Ok(Ok(())) => {
                    self.vcam.mark_installed();
                    Installation::Installed
                }
                Ok(Err(e)) if vcam::cancelled(&e) => Installation::Cancelled,
                Ok(Err(e)) => Installation::Failed(format!("{e:#}")),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Installation::Failed("Installer stopped unexpectedly".into())
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    ui.spinner();
                    ui.label("Installing webcam…");
                    return;
                }
            };
        }
        match self.vcam.get() {
            VcamState::Checking => {
                ui.label("Checking webcam…");
            }
            VcamState::Streaming => {
                ui.colored_label(ACCENT, "Webcam in use");
            }
            VcamState::Idle => {
                let text = if matches!(self.installation, Installation::Installed) {
                    "Webcam installed"
                } else {
                    "Webcam ready"
                };
                ui.label(text)
                    .on_hover_text(format!("Select \"{}\" in OBS, Zoom or Teams", vcam_shared::FRIENDLY_NAME));
            }
            VcamState::NotInstalled => {
                let button = egui::Button::new(RichText::new("Install webcam").color(Color32::BLACK)).fill(ACCENT);
                let response = ui.add(button).on_hover_text("Requires administrator rights once");
                if response.clicked() && !response.double_clicked() {
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.installation = Installation::Running(rx);
                    std::thread::spawn(move || {
                        let _ = tx.send(vcam::install(None));
                    });
                }
            }
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let frame = self.worker.shared.frame.lock().unwrap().clone();
        let Some(frame) = frame else {
            self.texture = None;
            return;
        };
        if frame.seq == self.shown_seq {
            return;
        }
        self.shown_seq = frame.seq;
        self.frame_size = [frame.width, frame.height];
        let image = ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
        match &mut self.texture {
            Some(t) => t.set(image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("liveview", image, TextureOptions::LINEAR)),
        }
    }
}

fn signal_row(ui: &mut egui::Ui, size: Option<[usize; 2]>, fps: f32) -> egui::Rect {
    ui.horizontal_wrapped(|ui| {
        let input = if let Some([w, h]) = size {
            let rate = if fps > 0.0 { format!("{fps:.1} fps") } else { "measuring fps…".into() };
            format!("{w}×{h} @ {rate}")
        } else {
            "—".into()
        };
        ui.label(format!("Camera input  {input}"));
        ui.add_space(8.0);
        ui.label(format!("Virtual camera  {}×{} @ {} fps", vcam_shared::WIDTH, vcam_shared::HEIGHT, vcam_shared::FPS));
    })
    .response
    .rect
}

fn movie_start_hint(model: &str, mode: Option<i64>, live_view: Option<i64>) -> bool {
    model == "ILCE-6300" && matches!(mode, Some(0x8050..=0x8054)) && live_view == Some(0)
}

fn empty_preview(ui: &mut egui::Ui, status: &Status, had_camera: bool, cam: &CameraState) {
    let value = |code| cam.props.get(&code).and_then(PropDesc::current_int);
    let (title, detail) = match status {
        Status::Searching { hint } => (
            if had_camera { "Connection lost — reconnecting…" } else { "No camera detected" },
            hint.as_deref().unwrap_or("Turn on the camera and connect it with a USB data cable."),
        ),
        Status::WrongMode(msg) => ("Wrong USB mode", msg.as_str()),
        Status::Error(msg) => {
            (if had_camera { "Connection lost — reconnecting…" } else { "Connection failed — retrying…" }, msg.as_str())
        }
        Status::Connecting(model) => ("Connecting…", model.as_str()),
        Status::Connected(model)
            if movie_start_hint(model, value(prop::EXPOSURE_PROGRAM_MODE), value(prop::SONY_LIVE_VIEW_STATUS)) =>
        {
            (
                "Waiting for live view…",
                "Turn the camera dial to M (photo). Once the preview appears, switch back to Movie. Keep USB connected.",
            )
        }
        Status::Connected(_) => (
            "Waiting for live view…",
            "Exit playback or MENU on the camera. If the preview stays blank, reconnect USB.",
        ),
    };
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.5 - 55.0).max(0.0));
        ui.label(RichText::new(title).size(22.0).strong());
        ui.add_space(10.0);
        if !matches!(status, Status::Connecting(_) | Status::Connected(_)) {
            let path = if ui.fonts_mut(|f| f.has_glyph(&egui::FontId::proportional(17.0), '→')) {
                "MENU → Setup → USB Connection → PC Remote"
            } else {
                "MENU > Setup > USB Connection > PC Remote"
            };
            ui.label(RichText::new(path).size(17.0).color(ACCENT));
            ui.add_space(6.0);
        }
        ui.label(detail);
    });
}

const LABEL_WIDTH: f32 = 96.0;

/// Exposure modes in which the camera decides exposure by itself.
fn is_auto_mode(mode: i64) -> bool {
    !matches!(mode, 1..=4 | 0x8050..=0x8053 | 0x8084..=0x8087)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_texture(ctx);
        let shared = self.worker.shared.clone();
        let status = shared.status.lock().unwrap().clone();
        let cam: Arc<CameraState> = shared.camera.lock().unwrap().clone();
        let fps = *shared.fps.lock().unwrap();
        let busy = shared.busy.load(Ordering::Relaxed);
        let connected = matches!(status, Status::Connected(_));
        if !connected {
            self.af_down = false;
        }

        self.had_camera |= connected;
        egui::TopBottomPanel::top("status").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                if let Status::Connected(model) = &status {
                    ui.strong(model);
                    if let Some(b) = cam.props.get(&prop::SONY_BATTERY_LEVEL) {
                        ui.label(format!("Battery {}", format_value(b.code, &b.current)));
                    }
                    if busy {
                        ui.spinner();
                    }
                }
                self.vcam_ui(ui);
            });
            let size = (connected && self.texture.is_some()).then_some(self.frame_size);
            signal_row(ui, size, fps);
            match &self.installation {
                Installation::Cancelled => {
                    ui.colored_label(ACCENT, "Installation cancelled at the Windows administrator prompt.");
                }
                Installation::Failed(e) => {
                    ui.colored_label(ACCENT, format!("Installation failed: {e}"));
                }
                _ => {}
            }
            if connected {
                if let Some((_, msg)) =
                    shared.notice.lock().unwrap().as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(6))
                {
                    ui.colored_label(ACCENT, msg);
                }
            }
            ui.add_space(4.0);
        });

        if connected {
            egui::SidePanel::right("controls").resizable(false).exact_width(316.0).show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.controls(ui, &cam, busy));
            });
        }

        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::from_gray(16))).show(ctx, |ui| {
            let avail = ui.available_size();
            match &self.texture {
                Some(tex) if connected => {
                    let [w, h] = self.frame_size;
                    let scale = (avail.x / w as f32).min(avail.y / h as f32);
                    let size = egui::vec2(w as f32 * scale, h as f32 * scale);
                    ui.centered_and_justified(|ui| {
                        ui.add(egui::Image::new((tex.id(), size)).fit_to_exact_size(size));
                    });
                }
                _ => {
                    empty_preview(ui, &status, self.had_camera, &cam);
                }
            }
        });

        // Keep the status line fresh even without frames.
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

impl App {
    fn controls(&mut self, ui: &mut egui::Ui, cam: &CameraState, busy: bool) {
        ui.add_space(6.0);
        ui.heading("Exposure");
        ui.add_space(4.0);

        let mode = cam.props.get(&prop::EXPOSURE_PROGRAM_MODE);
        if let Some(m) = mode {
            ui.horizontal(|ui| {
                ui.add_sized([LABEL_WIDTH, 18.0], egui::Label::new("Mode"));
                ui.label(RichText::new(format_value(m.code, &m.current)).strong());
            });
        }

        egui::Grid::new("exposure").num_columns(2).spacing([6.0, 6.0]).show(ui, |ui| {
            for code in [
                prop::F_NUMBER,
                prop::SONY_SHUTTER_SPEED,
                prop::SONY_ISO,
                prop::EXPOSURE_BIAS,
                prop::WHITE_BALANCE,
                prop::SONY_COLOR_TEMP,
            ] {
                self.prop_row(ui, cam, code, busy);
            }
        });

        if let Some(m) = mode.and_then(PropDesc::current_int) {
            if is_auto_mode(m) {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Exposure is automatic in this mode. Turn the mode dial to P, A, S or M to change it.")
                        .small()
                        .color(Color32::GRAY),
                );
            }
        }

        ui.add_space(12.0);
        ui.separator();
        ui.heading("Focus");
        ui.add_space(4.0);
        egui::Grid::new("focus").num_columns(2).spacing([6.0, 6.0]).show(ui, |ui| {
            self.prop_row(ui, cam, prop::FOCUS_MODE, busy);
            if let Some(f) = cam.props.get(&prop::SONY_FOCUS_FOUND) {
                ui.label("Status");
                let text = format_value(f.code, &f.current);
                let color = match f.current_int() {
                    Some(2 | 6) => Color32::from_rgb(80, 180, 90),
                    Some(3 | 7) => ACCENT,
                    _ => Color32::GRAY,
                };
                ui.label(RichText::new(text).color(color))
                    .on_hover_text("Camera report. Continuous AF can adjust focus without locking.");
                ui.end_row();
            }
        });
        ui.add_space(6.0);

        if cam.supported.contains(&prop::SONY_S1) {
            let resp = ui
                .add_sized([300.0, 32.0], egui::Button::new(if self.af_down {
                    "Half-press held"
                } else {
                    "Autofocus (hold)"
                }))
                .on_hover_text("Half-presses the shutter button while held");
            let down = autofocus_held(&resp, self.af_down);
            if down != self.af_down {
                self.af_down = down;
                self.worker.send(Command::HalfPress(down));
            }
        }

        if cam.supported.contains(&prop::SONY_NEAR_FAR) {
            ui.add_space(6.0);
            ui.label("Manual focus");
            ui.horizontal(|ui| {
                for (label, step) in [("⏪ Near", -7), ("◀", -3), ("‹", -1), ("›", 1), ("▶", 3), ("Far ⏩", 7)] {
                    if ui.button(label).clicked() {
                        self.worker.send(Command::FocusStep(step));
                    }
                }
            });
        } else {
            ui.add_space(4.0);
            ui.label(
                RichText::new("This camera does not offer remote manual focus; use the focus ring.")
                    .small()
                    .color(Color32::GRAY),
            );
        }

        ui.add_space(12.0);
        ui.separator();
        egui::CollapsingHeader::new("All properties").default_open(false).show(ui, |ui| {
            egui::Grid::new("all").num_columns(2).striped(true).show(ui, |ui| {
                for p in cam.props.values() {
                    let name = codes::prop_name(p.code).map_or_else(|| format!("0x{:04X}", p.code), str::to_owned);
                    ui.label(RichText::new(name).small());
                    let mut v = format_value(p.code, &p.current);
                    if p.adjustable() {
                        v.push_str("  ✎");
                    }
                    ui.label(RichText::new(v).small());
                    ui.end_row();
                }
            });
        });
    }

    fn prop_row(&mut self, ui: &mut egui::Ui, cam: &CameraState, code: u16, busy: bool) {
        let Some(p) = cam.props.get(&code) else { return };
        let label = match code {
            prop::EXPOSURE_BIAS => "Exposure comp.",
            prop::SONY_COLOR_TEMP => "Color temp.",
            _ => codes::prop_name(code).unwrap_or("?"),
        };
        ui.add_sized([LABEL_WIDTH, 20.0], egui::Label::new(label));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let editable = p.adjustable();
            let current = if code == prop::SONY_COLOR_TEMP && p.current_int() == Some(0) {
                "—".to_owned()
            } else {
                format_value(code, &p.current)
            };
            // Properties that move in steps get ◀ ▶ buttons.
            let steppable = p.steppable();
            ui.add_enabled_ui(editable && !busy, |ui| {
                if steppable && ui.small_button("◀").clicked() {
                    self.worker.send(Command::Step { code, dir: StepDirection::Down });
                }
                let choices: Vec<&Value> = p
                    .choices()
                    .map(|c| {
                        c.iter()
                            .filter(|v| code != prop::SONY_ISO || v.as_int().is_some_and(|i| i >> 24 == 0) || **v == p.current)
                            .collect()
                    })
                    .unwrap_or_default();
                if editable && !choices.is_empty() {
                    egui::ComboBox::from_id_salt(("prop", code))
                        .width(132.0)
                        .selected_text(&current)
                        .height(400.0)
                        .show_ui(ui, |ui| {
                            for v in choices {
                                if ui.selectable_label(*v == p.current, format_value(code, v)).clicked() {
                                    if let Some(value) = v.as_int() {
                                        self.worker.send(Command::SetValue { code, value });
                                    }
                                }
                            }
                        });
                } else {
                    ui.add_sized([132.0, 20.0], egui::Label::new(RichText::new(&current).strong()));
                }
                if steppable && ui.small_button("▶").clicked() {
                    self.worker.send(Command::Step { code, dir: StepDirection::Up });
                }
            });
        });
        ui.end_row();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autofocus_survives_click_timeout_and_releases_on_focus_loss() {
        let ctx = egui::Context::default();
        let pos = egui::pos2(40.0, 20.0);
        let mut held = false;
        let mut update = |time, focused, pressed: Option<bool>| {
            let mut input = egui::RawInput { time: Some(time), focused, ..Default::default() };
            input.events.push(egui::Event::PointerMoved(pos));
            if let Some(pressed) = pressed {
                input.events.push(egui::Event::PointerButton {
                    pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                });
            }
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let button = ui.add_sized([300.0, 32.0], egui::Button::new("Autofocus"));
                    held = autofocus_held(&button, held);
                });
            });
            held
        };
        assert!(!update(0.0, true, None));
        assert!(update(0.1, true, Some(true)));
        assert!(update(2.5, true, None));
        assert!(!update(2.6, true, Some(false)));
        assert!(update(3.0, true, Some(true)));
        assert!(!update(3.1, false, None));
        assert!(!update(3.2, true, None));
    }

    #[test]
    fn movie_hint_requires_an_idle_a6300_in_movie_mode() {
        assert!(movie_start_hint("ILCE-6300", Some(0x8053), Some(0)));
        assert!(!movie_start_hint("ILCE-6300", Some(0x8053), Some(1)));
        assert!(!movie_start_hint("ILCE-6300", Some(1), Some(0)));
        assert!(!movie_start_hint("ILCE-6300", None, Some(0)));
        assert!(!movie_start_hint("Other", Some(0x8053), Some(0)));
    }

    #[test]
    fn signal_labels_fit_the_minimum_window() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 400.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let bounds = ui.max_rect();
                for (size, fps) in [(None, 0.0), (Some([1024, 576]), 0.0), (Some([1024, 576]), 29.8)] {
                    let row = signal_row(ui, size, fps);
                    assert!(bounds.contains_rect(row));
                    assert!(row.height() < 30.0);
                }
            });
        });
    }
}

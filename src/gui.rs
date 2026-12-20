use crate::config::{
    collect_images_from_dir, format_duration_human, format_time_hhmm, is_on_battery,
    is_supported_image, local_time_minutes, DaemonState, FadeStyle, IpcCommand, OrderMode,
    ScalingMode, SlideshowConfig, TimePeriod, TimeUnit, WallpaperSchedule,
};
use crate::daemon::{
    is_daemon_running, is_systemd_autostart_enabled, send_ipc_command, set_systemd_autostart,
    spawn_daemon_background, stop_daemon,
};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, RichText, Sense, Stroke, TextureHandle, TextureOptions,
    Vec2,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScheduleFilter {
    All,
    ActiveNow,
    Always,
    Day,
    Night,
}

impl ScheduleFilter {
    fn label(&self) -> &'static str {
        match self {
            ScheduleFilter::All => "All",
            ScheduleFilter::ActiveNow => "Active Now",
            ScheduleFilter::Always => "Always",
            ScheduleFilter::Day => "☀ Day",
            ScheduleFilter::Night => "🌙 Night",
        }
    }
}

struct ThumbnailResult {
    path: PathBuf,
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    orig_dims: (u32, u32),
}

enum ThumbState {
    Loading,
    Ready {
        texture: TextureHandle,
        orig_dims: (u32, u32),
    },
    Failed,
}

pub struct SlideshowApp {
    config: SlideshowConfig,
    saved_config: SlideshowConfig,
    auto_save: bool,
    status_toast: Option<(String, Instant)>,
    daemon_state: Option<DaemonState>,
    last_state_poll: Instant,
    on_battery: bool,
    last_power_poll: Instant,
    systemd_autostart: bool,
    search_query: String,
    filter_only_selected: bool,
    schedule_filter: ScheduleFilter,
    thumbnails: HashMap<PathBuf, ThumbState>,
    thumb_tx: Sender<ThumbnailResult>,
    thumb_rx: Receiver<ThumbnailResult>,
    in_flight_thumbs: HashSet<PathBuf>,
}

impl SlideshowApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::configure_theme(&cc.egui_ctx);

        let config = SlideshowConfig::load();
        let saved_config = config.clone();

        // Automatically start the background daemon if not already running
        if !is_daemon_running() {
            let _ = spawn_daemon_background();
        }

        let (thumb_tx, thumb_rx) = channel();

        Self {
            config,
            saved_config,
            auto_save: false,
            status_toast: None,
            daemon_state: DaemonState::load(),
            last_state_poll: Instant::now() - Duration::from_secs(5),
            on_battery: is_on_battery(),
            last_power_poll: Instant::now(),
            systemd_autostart: is_systemd_autostart_enabled(),
            search_query: String::new(),
            filter_only_selected: false,
            schedule_filter: ScheduleFilter::All,
            thumbnails: HashMap::new(),
            thumb_tx,
            thumb_rx,
            in_flight_thumbs: HashSet::new(),
        }
    }

    fn configure_theme(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        // CachyOS / COSMIC inspired dark slate + emerald/cyan accent palette
        visuals.window_fill = Color32::from_rgb(17, 20, 28);
        visuals.panel_fill = Color32::from_rgb(22, 26, 36);
        visuals.faint_bg_color = Color32::from_rgb(28, 33, 46);
        visuals.extreme_bg_color = Color32::from_rgb(12, 14, 20);
        visuals.selection.bg_fill = Color32::from_rgb(0, 180, 150);
        visuals.selection.stroke = Stroke::new(1.5_f32, Color32::from_rgb(80, 245, 210));
        visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(28, 34, 46);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 42, 58);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(46, 56, 78);
        visuals.widgets.active.bg_fill = Color32::from_rgb(0, 165, 140);
        ctx.set_visuals(visuals);
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some((msg.into(), Instant::now()));
    }

    fn has_unsaved_changes(&self) -> bool {
        self.config != self.saved_config
    }

    fn save_and_notify_daemon(&mut self, show_msg: bool) {
        self.config.sanitize();
        if let Err(err) = self.config.save() {
            self.show_toast(format!("Failed to save config: {err}"));
            return;
        }
        self.saved_config = self.config.clone();
        if is_daemon_running() {
            let _ = send_ipc_command(&IpcCommand::Reload);
        } else {
            let _ = spawn_daemon_background();
        }
        if show_msg {
            let period = self.config.current_time_period();
            let active_now = self.config.enabled_wallpapers_for_period(period).len();
            let total_enabled = self.config.enabled_wallpapers().len();
            self.show_toast(format!(
                "Saved ({active_now} active for {} {}, {total_enabled} selected total)",
                period.icon(),
                period.as_str()
            ));
        }
    }

    fn maybe_auto_save(&mut self) {
        if self.auto_save && self.has_unsaved_changes() {
            self.save_and_notify_daemon(false);
        }
    }

    fn request_thumbnail(&mut self, path: &PathBuf, ctx: &egui::Context) {
        if self.thumbnails.contains_key(path) || self.in_flight_thumbs.contains(path) {
            return;
        }
        if self.in_flight_thumbs.len() >= 8 {
            return;
        }

        self.in_flight_thumbs.insert(path.clone());
        self.thumbnails.insert(path.clone(), ThumbState::Loading);

        let path_clone = path.clone();
        let tx = self.thumb_tx.clone();
        let ctx_clone = ctx.clone();

        rayon::spawn(move || {
            if let Ok(img) = image::open(&path_clone) {
                let orig_dims = (img.width(), img.height());
                let thumb = img.thumbnail(320, 180).to_rgba8();
                let width = thumb.width() as usize;
                let height = thumb.height() as usize;
                let pixels = thumb.into_raw();
                let _ = tx.send(ThumbnailResult {
                    path: path_clone,
                    width,
                    height,
                    pixels,
                    orig_dims,
                });
            } else {
                let _ = tx.send(ThumbnailResult {
                    path: path_clone,
                    width: 0,
                    height: 0,
                    pixels: Vec::new(),
                    orig_dims: (0, 0),
                });
            }
            ctx_clone.request_repaint();
        });
    }

    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok(res) = self.thumb_rx.try_recv() {
            self.in_flight_thumbs.remove(&res.path);
            if res.width > 0 && res.height > 0 {
                let color_image =
                    egui::ColorImage::from_rgba_unmultiplied([res.width, res.height], &res.pixels);
                let texture = ctx.load_texture(
                    res.path.to_string_lossy(),
                    color_image,
                    TextureOptions::LINEAR,
                );
                self.thumbnails.insert(
                    res.path,
                    ThumbState::Ready {
                        texture,
                        orig_dims: res.orig_dims,
                    },
                );
            } else {
                self.thumbnails.insert(res.path, ThumbState::Failed);
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        if dropped.is_empty() {
            return;
        }
        let mut to_add = Vec::new();
        for file in dropped {
            if let Some(path) = file.path {
                if path.is_dir() {
                    to_add.extend(collect_images_from_dir(&path));
                } else if is_supported_image(&path) {
                    to_add.push(path);
                }
            }
        }
        if !to_add.is_empty() {
            let added = self.config.add_paths(to_add);
            if added > 0 {
                self.maybe_auto_save();
                self.show_toast(format!("Added {added} photo(s) via drag & drop"));
            }
        }
    }

    fn render_time_picker(ui: &mut egui::Ui, label: &str, minutes: &mut u16) -> bool {
        let mut h = (*minutes / 60) % 24;
        let mut m = *minutes % 60;
        let mut changed = false;

        ui.horizontal(|ui| {
            ui.label(label);
            let h_resp = ui.add(
                egui::DragValue::new(&mut h)
                    .range(0..=23)
                    .speed(0.15)
                    .custom_formatter(|v, _| format!("{:02}", v.round() as u16)),
            );
            ui.label(RichText::new(":").strong());
            let m_resp = ui.add(
                egui::DragValue::new(&mut m)
                    .range(0..=59)
                    .speed(0.5)
                    .custom_formatter(|v, _| format!("{:02}", v.round() as u16)),
            );
            if h_resp.changed() || m_resp.changed() {
                *minutes = (h % 24) * 60 + (m % 60);
                changed = true;
            }
        });
        changed
    }

    fn paint_day_night_timeline(
        ui: &mut egui::Ui,
        day_start: u16,
        night_start: u16,
        now_mins: u16,
    ) {
        let bar_w = ui.available_width().max(120.0);
        let bar_h = 14.0_f32;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(bar_w, bar_h), Sense::hover());

        let painter = ui.painter();
        let night_col = Color32::from_rgb(40, 52, 102);
        let day_col = Color32::from_rgb(225, 170, 58);

        // Base Night fill
        painter.rect_filled(rect, CornerRadius::same(4), night_col);

        // Overlay Day span(s)
        let d = (day_start % 1440) as f32 / 1440.0;
        let n = (night_start % 1440) as f32 / 1440.0;
        if day_start == night_start {
            painter.rect_filled(rect, CornerRadius::same(4), day_col);
        } else if d < n {
            let day_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left() + d * rect.width(), rect.top()),
                egui::pos2(rect.left() + n * rect.width(), rect.bottom()),
            );
            painter.rect_filled(day_rect, CornerRadius::same(2), day_col);
        } else {
            // Wrapped day span: [d..1.0] and [0.0..n]
            let r1 = egui::Rect::from_min_max(
                egui::pos2(rect.left() + d * rect.width(), rect.top()),
                egui::pos2(rect.right(), rect.bottom()),
            );
            let r2 = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top()),
                egui::pos2(rect.left() + n * rect.width(), rect.bottom()),
            );
            painter.rect_filled(r1, CornerRadius::same(2), day_col);
            painter.rect_filled(r2, CornerRadius::same(2), day_col);
        }

        // Border around timeline
        painter.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(1.0_f32, Color32::from_rgb(65, 76, 105)),
            egui::StrokeKind::Inside,
        );

        // Current time marker needle
        let now_frac = (now_mins % 1440) as f32 / 1440.0;
        let now_x = rect.left() + now_frac * rect.width();
        painter.line_segment(
            [
                egui::pos2(now_x, rect.top() - 2.0),
                egui::pos2(now_x, rect.bottom() + 2.0),
            ],
            Stroke::new(2.2_f32, Color32::from_rgb(90, 245, 215)),
        );

        resp.on_hover_text(format!(
            "Current time: {}\n☀ Day: {} – {}\n🌙 Night: {} – {}",
            format_time_hhmm(now_mins),
            format_time_hhmm(day_start),
            format_time_hhmm(night_start),
            format_time_hhmm(night_start),
            format_time_hhmm(day_start),
        ));

        // Compact hour axis labels
        let axis_h = 12.0_f32;
        let (axis_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, axis_h), Sense::hover());
        for (frac, lbl, align) in [
            (0.0_f32, "00h", egui::Align2::LEFT_TOP),
            (0.25_f32, "06h", egui::Align2::CENTER_TOP),
            (0.5_f32, "12h", egui::Align2::CENTER_TOP),
            (0.75_f32, "18h", egui::Align2::CENTER_TOP),
            (1.0_f32, "24h", egui::Align2::RIGHT_TOP),
        ] {
            ui.painter().text(
                egui::pos2(axis_rect.left() + frac * axis_rect.width(), axis_rect.top()),
                align,
                lbl,
                FontId::proportional(9.5),
                Color32::from_gray(135),
            );
        }
    }

    fn render_battery_pause_button(
        ui: &mut egui::Ui,
        enabled: &mut bool,
        on_battery: bool,
    ) -> bool {
        let desired_size = Vec2::new(ui.available_width().max(180.0), 36.0);
        let (rect, mut resp) = ui.allocate_exact_size(desired_size, Sense::click());
        let mut changed = false;
        if resp.clicked() {
            *enabled = !*enabled;
            changed = true;
            resp.mark_changed();
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let active_now = *enabled && on_battery;
        let hovered = resp.hovered();

        let (bg, border, text_col, track_col) = if active_now {
            (
                if hovered {
                    Color32::from_rgb(64, 50, 26)
                } else {
                    Color32::from_rgb(50, 40, 22)
                },
                Color32::from_rgb(240, 185, 75),
                Color32::from_rgb(255, 224, 140),
                Color32::from_rgb(235, 175, 60),
            )
        } else if *enabled {
            (
                if hovered {
                    Color32::from_rgb(26, 54, 58)
                } else {
                    Color32::from_rgb(20, 43, 47)
                },
                Color32::from_rgb(70, 215, 180),
                Color32::from_rgb(175, 250, 232),
                Color32::from_rgb(40, 200, 165),
            )
        } else {
            (
                if hovered {
                    Color32::from_rgb(31, 37, 52)
                } else {
                    Color32::from_rgb(20, 24, 35)
                },
                if hovered {
                    Color32::from_rgb(76, 88, 116)
                } else {
                    Color32::from_rgb(50, 58, 78)
                },
                Color32::from_gray(205),
                Color32::from_rgb(54, 62, 82),
            )
        };

        let painter = ui.painter();
        let radius = CornerRadius::same(9);
        painter.rect_filled(rect, radius, bg);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(if *enabled { 1.25_f32 } else { 1.0_f32 }, border),
            egui::StrokeKind::Inside,
        );

        // Left icon + title
        let label_text = if active_now {
            "🔋 Pause Timer on Battery  •  Active"
        } else {
            "🔋 Pause Timer on Battery"
        };
        painter.text(
            egui::pos2(rect.left() + 12.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label_text,
            FontId::proportional(13.0),
            text_col,
        );

        // Right animated capsule toggle switch
        let anim = ui.ctx().animate_bool_responsive(resp.id, *enabled);
        let track_w = 34.0_f32;
        let track_h = 18.0_f32;
        let track_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - 12.0 - track_w * 0.5, rect.center().y),
            Vec2::new(track_w, track_h),
        );
        painter.rect_filled(track_rect, CornerRadius::same(9), track_col);

        let knob_r = 6.5_f32;
        let knob_x = egui::lerp((track_rect.left() + 9.0)..=(track_rect.right() - 9.0), anim);
        let knob_col = if *enabled {
            Color32::from_rgb(245, 252, 255)
        } else {
            Color32::from_gray(190)
        };
        painter.circle_filled(egui::pos2(knob_x, track_rect.center().y), knob_r, knob_col);

        let status_note = if on_battery {
            "Power status: On battery (discharging)"
        } else {
            "Power status: Plugged in (AC)"
        };
        resp.on_hover_text(format!(
            "Automatically pause the rotation countdown timer while running on battery power.\nManual Prev / Fade Next buttons still work anytime.\n{status_note}"
        ));

        changed
    }

    fn render_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.heading(
                RichText::new("🖼 CachyOS Wallpaper Slideshow")
                    .color(Color32::from_rgb(90, 240, 210))
                    .strong(),
            );
            ui.add_space(12.0);

            let running = self.daemon_state.is_some();
            let paused = self
                .daemon_state
                .as_ref()
                .map(|s| s.paused)
                .unwrap_or(self.config.paused);
            let battery_paused = self
                .daemon_state
                .as_ref()
                .map(|s| s.battery_paused)
                .unwrap_or(self.config.pause_on_battery && self.on_battery);

            let (badge_text, badge_color) = if !running {
                ("● Daemon Stopped", Color32::from_rgb(235, 95, 95))
            } else if paused {
                ("⏸ Rotation Paused", Color32::from_rgb(240, 190, 75))
            } else if battery_paused {
                ("🔋 Paused (On Battery)", Color32::from_rgb(240, 190, 75))
            } else {
                ("● Smooth Rotation Active", Color32::from_rgb(70, 230, 155))
            };

            egui::Frame::NONE
                .fill(Color32::from_rgb(30, 36, 50))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.label(RichText::new(badge_text).color(badge_color).strong());
                });

            // Live Day / Night indicator pill
            let now_mins = local_time_minutes();
            let period = self.config.period_for_minutes(now_mins);
            let (p_text, p_fg, p_bg) = match period {
                TimePeriod::Day => (
                    format!("☀ Day ({})", format_time_hhmm(now_mins)),
                    Color32::from_rgb(255, 215, 95),
                    Color32::from_rgb(48, 40, 22),
                ),
                TimePeriod::Night => (
                    format!("🌙 Night ({})", format_time_hhmm(now_mins)),
                    Color32::from_rgb(155, 180, 255),
                    Color32::from_rgb(28, 34, 62),
                ),
            };
            let period_resp = egui::Frame::NONE
                .fill(p_bg)
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.label(RichText::new(p_text).color(p_fg).strong());
                })
                .response;
            period_resp.on_hover_text(format!(
                "Day schedule: {} – {}\nNight schedule: {} – {}",
                format_time_hhmm(self.config.day_start_minutes),
                format_time_hhmm(self.config.night_start_minutes),
                format_time_hhmm(self.config.night_start_minutes),
                format_time_hhmm(self.config.day_start_minutes),
            ));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop_quit_btn = egui::Button::new(
                    RichText::new("⏹ Stop Daemon & Quit")
                        .strong()
                        .color(Color32::from_rgb(255, 225, 225)),
                )
                .fill(Color32::from_rgb(135, 38, 48));

                if ui
                    .add(stop_quit_btn)
                    .on_hover_text(
                        "Completely stop the background slideshow daemon and close this window",
                    )
                    .clicked()
                {
                    let _ = stop_daemon();
                    self.daemon_state = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                let unsaved = self.has_unsaved_changes();
                let save_btn = egui::Button::new(
                    RichText::new(if unsaved {
                        "💾 Save & Apply Selection *"
                    } else {
                        "✔ Selection Saved"
                    })
                    .strong()
                    .color(if unsaved {
                        Color32::from_rgb(15, 20, 25)
                    } else {
                        Color32::from_gray(220)
                    }),
                )
                .fill(if unsaved {
                    Color32::from_rgb(65, 225, 180)
                } else {
                    Color32::from_rgb(42, 50, 68)
                });

                if ui.add(save_btn).clicked() {
                    self.save_and_notify_daemon(true);
                }

                ui.checkbox(&mut self.auto_save, "Auto-apply");

                if let Some((msg, ts)) = &self.status_toast {
                    if ts.elapsed() < Duration::from_secs(4) {
                        ui.label(
                            RichText::new(msg)
                                .color(Color32::from_rgb(120, 240, 195))
                                .italics(),
                        );
                    }
                }
            });
        });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let now_mins = local_time_minutes();
        let current_period = self.config.period_for_minutes(now_mins);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. Live Playback & Countdown Card
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(26, 31, 44))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("⏱ Live Rotation Status")
                            .font(FontId::proportional(16.0))
                            .strong()
                            .color(Color32::from_rgb(120, 235, 210)),
                    );
                    ui.add_space(6.0);

                    if let Some(state) = self.daemon_state.clone() {
                        let curr_name = state
                            .current_wallpaper
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "None".to_string());
                        let next_name = state
                            .next_wallpaper
                            .as_ref()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "None".to_string());

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Current:").color(Color32::from_gray(165)));
                            ui.label(RichText::new(curr_name).strong());
                        });

                        // Current wallpaper live brightness slider
                        if let Some(curr_path) = &state.current_wallpaper {
                            if let Some(idx) = self
                                .config
                                .wallpapers
                                .iter()
                                .position(|w| &w.path == curr_path)
                            {
                                let mut brightness = self.config.wallpapers[idx].brightness;
                                let mut brightness_changed = false;
                                ui.horizontal(|ui| {
                                    let b_color = if brightness == 0 {
                                        Color32::from_gray(160)
                                    } else if brightness > 0 {
                                        Color32::from_rgb(255, 215, 80)
                                    } else {
                                        Color32::from_rgb(100, 165, 240)
                                    };
                                    ui.label(
                                        RichText::new("☀ Brightness:")
                                            .small()
                                            .color(b_color)
                                            .strong(),
                                    );
                                    let s_resp = ui.add(
                                        egui::Slider::new(&mut brightness, -100..=100)
                                            .suffix("%")
                                            .show_value(true),
                                    );
                                    if s_resp.changed() {
                                        brightness_changed = true;
                                    }
                                    if brightness != 0
                                        && ui
                                            .small_button("↺")
                                            .on_hover_text("Reset to 0%")
                                            .clicked()
                                    {
                                        brightness = 0;
                                        brightness_changed = true;
                                    }
                                });
                                if brightness_changed {
                                    self.config.wallpapers[idx].brightness = brightness;
                                    self.maybe_auto_save();
                                }
                            }
                        }

                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Up Next:").color(Color32::from_gray(165)));
                            ui.label(RichText::new(next_name).color(Color32::from_gray(205)));
                        });

                        ui.add_space(6.0);
                        let rem = state.remaining_secs();
                        let total_cycle = state.cycle_duration_ms as f64 / 1000.0;
                        let prog = if state.paused || state.battery_paused {
                            0.0
                        } else {
                            state.progress_fraction()
                        };

                        let bar_text = if state.transitioning {
                            "Crossfading wallpaper now...".to_string()
                        } else if state.paused {
                            "Paused".to_string()
                        } else if state.battery_paused {
                            "🔋 Timer paused on battery".to_string()
                        } else if state.active_rotation_count == 0 {
                            format!(
                                "No wallpapers scheduled for {} {}",
                                current_period.icon(),
                                current_period.as_str()
                            )
                        } else {
                            format!(
                                "Next switch in {} (cycle: {})",
                                format_duration_human(rem),
                                format_duration_human(total_cycle)
                            )
                        };

                        ui.add(
                            egui::ProgressBar::new(prog)
                                .text(bar_text)
                                .animate(state.transitioning),
                        );

                        ui.add_space(8.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("⏮ Prev").clicked() {
                                let _ = send_ipc_command(&IpcCommand::Prev);
                            }
                            let pause_label = if state.paused {
                                "▶ Resume"
                            } else {
                                "⏸ Pause"
                            };
                            if ui.button(pause_label).clicked() {
                                let _ = send_ipc_command(&IpcCommand::TogglePause);
                                self.config.paused = !state.paused;
                                self.saved_config.paused = self.config.paused;
                            }
                            if ui
                                .button(
                                    RichText::new("⏭ Fade Next Now")
                                        .color(Color32::from_rgb(90, 240, 200)),
                                )
                                .clicked()
                            {
                                if self.has_unsaved_changes() {
                                    self.save_and_notify_daemon(false);
                                }
                                let _ = send_ipc_command(&IpcCommand::Next);
                            }
                        });

                        ui.add_space(6.0);
                        let stop_btn = egui::Button::new(
                            RichText::new("⏹ Stop & Exit Background Daemon")
                                .color(Color32::from_rgb(255, 195, 195))
                                .strong(),
                        )
                        .fill(Color32::from_rgb(95, 32, 40));

                        if ui
                            .add_sized([ui.available_width(), 28.0], stop_btn)
                            .on_hover_text(
                                "Completely shut down the background slideshow daemon process",
                            )
                            .clicked()
                        {
                            let _ = stop_daemon();
                            self.daemon_state = None;
                            self.show_toast("Background daemon stopped completely");
                        }
                    } else {
                        ui.label(
                            RichText::new("Background daemon is currently stopped.")
                                .color(Color32::from_rgb(235, 140, 140)),
                        );
                        if ui.button("▶ Start Background Daemon Now").clicked() {
                            self.save_and_notify_daemon(false);
                            let _ = spawn_daemon_background();
                            self.show_toast("Started background slideshow daemon");
                        }
                    }

                    ui.add_space(8.0);
                    let on_bat = self
                        .daemon_state
                        .as_ref()
                        .map(|s| s.battery_paused || self.on_battery)
                        .unwrap_or(self.on_battery);
                    if Self::render_battery_pause_button(
                        ui,
                        &mut self.config.pause_on_battery,
                        on_bat,
                    ) {
                        self.maybe_auto_save();
                    }

                    ui.add_space(6.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        let mut autostart = self.systemd_autostart;
                        if ui
                            .checkbox(&mut autostart, "Autostart daemon on login (systemd)")
                            .changed()
                        {
                            if let Err(err) = set_systemd_autostart(autostart) {
                                self.show_toast(format!("Systemd update error: {err}"));
                            } else {
                                self.systemd_autostart = autostart;
                                self.show_toast(if autostart {
                                    "Enabled systemd user service for login autostart"
                                } else {
                                    "Disabled systemd autostart service"
                                });
                            }
                        }
                    });
                });

            ui.add_space(12.0);

            // 2. Day / Night Schedule Card
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(26, 31, 44))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("☀/🌙 Day & Night Schedule")
                                .font(FontId::proportional(16.0))
                                .strong()
                                .color(Color32::from_rgb(120, 235, 210)),
                        );
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Tag photos as Day, Night, or Always. The daemon automatically switches pools at the times below.",
                        )
                        .small()
                        .color(Color32::from_gray(165)),
                    );
                    ui.add_space(6.0);

                    let mut schedule_changed = false;
                    ui.horizontal(|ui| {
                        if Self::render_time_picker(
                            ui,
                            "☀ Day:",
                            &mut self.config.day_start_minutes,
                        ) {
                            schedule_changed = true;
                        }
                        ui.add_space(10.0);
                        if Self::render_time_picker(
                            ui,
                            "🌙 Night:",
                            &mut self.config.night_start_minutes,
                        ) {
                            schedule_changed = true;
                        }
                    });
                    if schedule_changed {
                        self.maybe_auto_save();
                    }

                    ui.add_space(6.0);
                    Self::paint_day_night_timeline(
                        ui,
                        self.config.day_start_minutes,
                        self.config.night_start_minutes,
                        now_mins,
                    );

                    // Pool breakdown counts
                    let mut day_only = 0usize;
                    let mut night_only = 0usize;
                    let mut always_cnt = 0usize;
                    for w in &self.config.wallpapers {
                        if w.enabled {
                            match w.schedule {
                                WallpaperSchedule::Always => always_cnt += 1,
                                WallpaperSchedule::Day => day_only += 1,
                                WallpaperSchedule::Night => night_only += 1,
                            }
                        }
                    }
                    let day_pool = day_only + always_cnt;
                    let night_pool = night_only + always_cnt;
                    let active_pool = match current_period {
                        TimePeriod::Day => day_pool,
                        TimePeriod::Night => night_pool,
                    };

                    ui.add_space(4.0);
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(18, 22, 32))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("☀ Day pool: {day_pool}"))
                                        .small()
                                        .color(Color32::from_rgb(245, 200, 90)),
                                )
                                .on_hover_text(format!(
                                    "{day_only} Day-only + {always_cnt} Always"
                                ));
                                ui.label(RichText::new("•").small().color(Color32::from_gray(110)));
                                ui.label(
                                    RichText::new(format!("🌙 Night pool: {night_pool}"))
                                        .small()
                                        .color(Color32::from_rgb(145, 175, 250)),
                                )
                                .on_hover_text(format!(
                                    "{night_only} Night-only + {always_cnt} Always"
                                ));
                            });
                            if active_pool == 0 && (day_only + night_only + always_cnt) > 0 {
                                ui.add_space(2.0);
                                ui.label(
                                    RichText::new(format!(
                                        "⚠ 0 selected photos match {} {} right now!",
                                        current_period.icon(),
                                        current_period.as_str()
                                    ))
                                    .small()
                                    .color(Color32::from_rgb(250, 170, 85)),
                                );
                            }
                        });
                });

            ui.add_space(12.0);

            // 3. Time Interval & Randomization Card
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(26, 31, 44))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("⏳ Switch Interval & Jitter")
                            .font(FontId::proportional(16.0))
                            .strong()
                            .color(Color32::from_rgb(120, 235, 210)),
                    );
                    ui.add_space(6.0);

                    // Time unit selector
                    ui.horizontal(|ui| {
                        ui.label("Time Unit:");
                        for unit in [TimeUnit::Seconds, TimeUnit::Minutes, TimeUnit::Hours] {
                            let selected = self.config.interval_unit == unit;
                            if ui.selectable_label(selected, unit.as_str()).clicked() && !selected {
                                let old_secs = self.config.base_interval_secs();
                                let old_jitter_secs = self.config.jitter_secs();
                                self.config.interval_unit = unit;
                                self.config.interval_value =
                                    ((old_secs / unit.multiplier_secs()) * 10.0).round() / 10.0;
                                if self.config.interval_value <= 0.1 {
                                    self.config.interval_value = 1.0;
                                }
                                self.config.jitter_value =
                                    ((old_jitter_secs / unit.multiplier_secs()) * 10.0).round()
                                        / 10.0;
                                self.maybe_auto_save();
                            }
                        }
                    });

                    ui.add_space(6.0);
                    let suffix = self.config.interval_unit.short_suffix();
                    let range = self.config.interval_unit.slider_range();

                    ui.label(RichText::new("Base Time Between Switches:").strong());
                    ui.horizontal(|ui| {
                        let slider_resp = ui.add(
                            egui::Slider::new(&mut self.config.interval_value, range)
                                .step_by(0.5)
                                .suffix(format!(" {suffix}")),
                        );
                        let field_resp = ui.add(
                            egui::DragValue::new(&mut self.config.interval_value)
                                .speed(0.5)
                                .range(0.1..=10000.0)
                                .suffix(format!(" {suffix}")),
                        );
                        if slider_resp.changed() || field_resp.changed() {
                            self.maybe_auto_save();
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    if ui
                        .checkbox(
                            &mut self.config.randomize_interval,
                            RichText::new("🎲 Randomize time interval (Jitter)").strong(),
                        )
                        .changed()
                    {
                        self.maybe_auto_save();
                    }
                    ui.label(
                        RichText::new(
                            "Adds/subtracts a random offset each cycle so switches aren't uniform.",
                        )
                        .small()
                        .color(Color32::from_gray(165)),
                    );

                    if self.config.randomize_interval {
                        ui.add_space(4.0);
                        let max_jitter = self
                            .config
                            .interval_unit
                            .jitter_slider_max(self.config.interval_value);
                        ui.horizontal(|ui| {
                            ui.label("± Variance:");
                            let j_slider = ui.add(
                                egui::Slider::new(&mut self.config.jitter_value, 0.0..=max_jitter)
                                    .step_by(0.25)
                                    .suffix(format!(" {suffix}")),
                            );
                            let j_field = ui.add(
                                egui::DragValue::new(&mut self.config.jitter_value)
                                    .speed(0.25)
                                    .range(0.0..=10000.0)
                                    .suffix(format!(" {suffix}")),
                            );
                            if j_slider.changed() || j_field.changed() {
                                self.maybe_auto_save();
                            }
                        });
                    }

                    let (min_s, max_s) = self.config.interval_bounds_secs();
                    ui.add_space(4.0);
                    egui::Frame::NONE
                        .fill(Color32::from_rgb(18, 22, 32))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            if (max_s - min_s).abs() < 0.5 {
                                ui.label(
                                    RichText::new(format!(
                                        "Fixed switch every {}",
                                        format_duration_human(min_s)
                                    ))
                                    .color(Color32::from_rgb(110, 230, 195)),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!(
                                        "Effective window: {}  to  {}",
                                        format_duration_human(min_s),
                                        format_duration_human(max_s)
                                    ))
                                    .color(Color32::from_rgb(110, 230, 195)),
                                );
                            }
                        });
                });

            ui.add_space(12.0);

            // 4. Crossfade & Order Settings Card
            egui::Frame::group(ui.style())
                .fill(Color32::from_rgb(26, 31, 44))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("✨ Crossfade & Order")
                            .font(FontId::proportional(16.0))
                            .strong()
                            .color(Color32::from_rgb(120, 235, 210)),
                    );
                    ui.add_space(6.0);

                    ui.label(RichText::new("Rotation Order:").strong());
                    ui.horizontal(|ui| {
                        for mode in [OrderMode::Shuffle, OrderMode::Sequential] {
                            let is_sel = self.config.order_mode == mode;
                            if ui.selectable_label(is_sel, mode.as_str()).clicked() && !is_sel {
                                self.config.order_mode = mode;
                                self.maybe_auto_save();
                            }
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(RichText::new("Fade Style:").strong());
                    ui.horizontal_wrapped(|ui| {
                        egui::ComboBox::from_id_salt("fade_style_combo")
                            .selected_text(self.config.fade_style.as_str())
                            .show_ui(ui, |ui| {
                                for style in [
                                    FadeStyle::Crossfade,
                                    FadeStyle::CenterExpand,
                                    FadeStyle::SoftWipe,
                                    FadeStyle::Random,
                                ] {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.fade_style,
                                            style,
                                            style.as_str(),
                                        )
                                        .changed()
                                    {
                                        self.maybe_auto_save();
                                    }
                                }
                            });

                        let is_random = self.config.fade_style == FadeStyle::Random;
                        if ui
                            .selectable_label(is_random, "🎲 Random")
                            .on_hover_text("Randomly pick one of the available fade styles on every transition")
                            .clicked()
                        {
                            self.config.fade_style = if is_random {
                                FadeStyle::Crossfade
                            } else {
                                FadeStyle::Random
                            };
                            self.maybe_auto_save();
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(RichText::new("Smooth Crossfade Duration:").strong());
                    ui.horizontal(|ui| {
                        let f_slider = ui.add(
                            egui::Slider::new(&mut self.config.fade_duration_secs, 0.5..=5.0)
                                .step_by(0.1)
                                .suffix(" s"),
                        );
                        let f_drag = ui.add(
                            egui::DragValue::new(&mut self.config.fade_duration_secs)
                                .speed(0.1)
                                .range(0.5..=10.0)
                                .suffix(" s"),
                        );
                        if f_slider.changed() || f_drag.changed() {
                            self.maybe_auto_save();
                        }
                    });

                    ui.add_space(8.0);
                    ui.label(RichText::new("Monitor Scaling Mode:").strong());
                    egui::ComboBox::from_id_salt("scaling_mode_combo")
                        .selected_text(self.config.scaling_mode.as_str())
                        .show_ui(ui, |ui| {
                            for mode in [ScalingMode::Zoom, ScalingMode::Fit, ScalingMode::Stretch]
                            {
                                if ui
                                    .selectable_value(
                                        &mut self.config.scaling_mode,
                                        mode,
                                        mode.as_str(),
                                    )
                                    .changed()
                                {
                                    self.maybe_auto_save();
                                }
                            }
                        });
                });
        });
    }

    fn render_gallery(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let current_period = self.config.current_time_period();

        // Gallery Toolbar
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(RichText::new("➕ Add Photos...").strong())
                .on_hover_text("Select one or more downloaded photos to load into the list")
                .clicked()
            {
                let start_dir = dirs::download_dir()
                    .or_else(dirs::picture_dir)
                    .unwrap_or_else(|| PathBuf::from("/home"));
                if let Some(files) = rfd::FileDialog::new()
                    .set_directory(start_dir)
                    .add_filter(
                        "Images",
                        &[
                            "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "pnm",
                        ],
                    )
                    .pick_files()
                {
                    let added = self.config.add_paths(files);
                    self.maybe_auto_save();
                    self.show_toast(format!("Loaded {added} new photo(s)"));
                }
            }

            if ui
                .button("📁 Add Folder...")
                .on_hover_text("Load all images from a folder")
                .clicked()
            {
                let start_dir = dirs::picture_dir()
                    .or_else(dirs::download_dir)
                    .unwrap_or_else(|| PathBuf::from("/home"));
                if let Some(dir) = rfd::FileDialog::new()
                    .set_directory(start_dir)
                    .pick_folder()
                {
                    let images = collect_images_from_dir(&dir);
                    let added = self.config.add_paths(images);
                    self.maybe_auto_save();
                    self.show_toast(format!("Loaded {added} photo(s) from folder"));
                }
            }

            if ui
                .button("📥 Import COSMIC Wallpapers")
                .on_hover_text("Import custom wallpapers configured in COSMIC Settings")
                .clicked()
            {
                let added = self.config.import_cosmic_wallpapers();
                self.maybe_auto_save();
                self.show_toast(format!("Imported {added} photo(s) from COSMIC Settings"));
            }

            ui.separator();

            if ui.button("✅ Select All").clicked() {
                for w in &mut self.config.wallpapers {
                    w.enabled = true;
                }
                self.maybe_auto_save();
            }

            if ui.button("⬜ Unselect All").clicked() {
                for w in &mut self.config.wallpapers {
                    w.enabled = false;
                }
                self.maybe_auto_save();
            }

            if ui.button("🔀 Invert").clicked() {
                for w in &mut self.config.wallpapers {
                    w.enabled = !w.enabled;
                }
                self.maybe_auto_save();
            }

            let mut batch_schedule: Option<WallpaperSchedule> = None;
            ui.menu_button("🕒 Batch Schedule ▾", |ui| {
                ui.label(
                    RichText::new("Assign all selected photos to:")
                        .small()
                        .color(Color32::from_gray(165)),
                );
                if ui.button("Always (Day & Night)").clicked() {
                    batch_schedule = Some(WallpaperSchedule::Always);
                    ui.close_menu();
                }
                if ui.button("☀ Day Only").clicked() {
                    batch_schedule = Some(WallpaperSchedule::Day);
                    ui.close_menu();
                }
                if ui.button("🌙 Night Only").clicked() {
                    batch_schedule = Some(WallpaperSchedule::Night);
                    ui.close_menu();
                }
            });
            if let Some(sched) = batch_schedule {
                let mut count = 0usize;
                for w in &mut self.config.wallpapers {
                    if w.enabled {
                        w.schedule = sched;
                        count += 1;
                    }
                }
                self.maybe_auto_save();
                self.show_toast(format!(
                    "Set {count} selected photo(s) to {}",
                    sched.as_str()
                ));
            }

            if ui
                .button(
                    RichText::new("🗑 Remove Unselected").color(Color32::from_rgb(235, 130, 130)),
                )
                .on_hover_text(
                    "Remove unchecked photos from the list (does not delete files on disk)",
                )
                .clicked()
            {
                let before = self.config.wallpapers.len();
                self.config.wallpapers.retain(|w| w.enabled);
                let removed = before.saturating_sub(self.config.wallpapers.len());
                self.maybe_auto_save();
                self.show_toast(format!("Removed {removed} unselected photo(s) from list"));
            }
        });

        ui.add_space(6.0);

        // Filter & Selection Counter Bar
        let total_count = self.config.wallpapers.len();
        let selected_count = self.config.wallpapers.iter().filter(|w| w.enabled).count();
        let active_now_count = self
            .config
            .wallpapers
            .iter()
            .filter(|w| w.enabled && w.schedule.matches_period(current_period))
            .count();

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!(
                    "Pool: {selected_count}/{total_count} selected  •  {} {} active: {active_now_count}",
                    current_period.icon(),
                    current_period.as_str(),
                ))
                .strong()
                .color(Color32::from_rgb(110, 235, 200)),
            );
            ui.add_space(10.0);
            ui.checkbox(&mut self.filter_only_selected, "Selected only");
            ui.add_space(10.0);

            for filt in [
                ScheduleFilter::All,
                ScheduleFilter::ActiveNow,
                ScheduleFilter::Always,
                ScheduleFilter::Day,
                ScheduleFilter::Night,
            ] {
                let sel = self.schedule_filter == filt;
                if ui.selectable_label(sel, filt.label()).clicked() {
                    self.schedule_filter = filt;
                }
            }

            ui.add_space(10.0);
            ui.label("🔍");
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text("Filter filename...")
                    .desired_width(160.0),
            );
            if !self.search_query.is_empty() && ui.small_button("✕").clicked() {
                self.search_query.clear();
            }
        });

        ui.separator();

        if self.config.wallpapers.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new(
                        "No wallpapers loaded yet.\nClick '➕ Add Photos...', '📁 Add Folder...', or drag & drop images here!",
                    )
                    .font(FontId::proportional(17.0))
                    .color(Color32::from_gray(160)),
                );
            });
            return;
        }

        let current_active_path = self
            .daemon_state
            .as_ref()
            .and_then(|s| s.current_wallpaper.clone());

        let query = self.search_query.trim().to_ascii_lowercase();
        let only_sel = self.filter_only_selected;
        let sched_filter = self.schedule_filter;

        let visible_indices: Vec<usize> = self
            .config
            .wallpapers
            .iter()
            .enumerate()
            .filter(|(_, item)| {
                if only_sel && !item.enabled {
                    return false;
                }
                let matches_sched = match sched_filter {
                    ScheduleFilter::All => true,
                    ScheduleFilter::ActiveNow => {
                        item.enabled && item.schedule.matches_period(current_period)
                    }
                    ScheduleFilter::Always => item.schedule == WallpaperSchedule::Always,
                    ScheduleFilter::Day => item.schedule == WallpaperSchedule::Day,
                    ScheduleFilter::Night => item.schedule == WallpaperSchedule::Night,
                };
                if !matches_sched {
                    return false;
                }
                if !query.is_empty() {
                    let s = item.path.to_string_lossy().to_ascii_lowercase();
                    if !s.contains(&query) {
                        return false;
                    }
                }
                true
            })
            .map(|(i, _)| i)
            .collect();

        if visible_indices.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No wallpapers match the current filter.")
                        .font(FontId::proportional(15.0))
                        .color(Color32::from_gray(155)),
                );
            });
            return;
        }

        // Request thumbnails for visible items
        for &idx in &visible_indices {
            let path = self.config.wallpapers[idx].path.clone();
            self.request_thumbnail(&path, ctx);
        }

        let mut remove_idx: Option<usize> = None;
        let mut set_now_path: Option<PathBuf> = None;
        let mut any_toggled = false;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail_w = ui.available_width().max(240.0);
                let card_w = 240.0_f32;
                let spacing = 12.0_f32;
                let cols = ((avail_w + spacing) / (card_w + spacing)).floor().max(1.0) as usize;

                egui::Grid::new("wallpaper_cards_grid")
                    .spacing(Vec2::new(spacing, spacing))
                    .show(ui, |ui| {
                        for (grid_pos, &idx) in visible_indices.iter().enumerate() {
                            let item = &mut self.config.wallpapers[idx];
                            let is_active =
                                current_active_path.as_ref() == Some(&item.path);
                            let file_exists = item.path.is_file();
                            let matches_now = item.schedule.matches_period(current_period);

                            let border_color = if is_active {
                                Color32::from_rgb(70, 245, 190)
                            } else if item.enabled && matches_now {
                                Color32::from_rgb(45, 145, 125)
                            } else if item.enabled {
                                // Enabled in rotation, waiting for the other time period
                                match item.schedule {
                                    WallpaperSchedule::Day => Color32::from_rgb(165, 125, 48),
                                    WallpaperSchedule::Night => Color32::from_rgb(80, 100, 175),
                                    WallpaperSchedule::Always => Color32::from_rgb(45, 145, 125),
                                }
                            } else {
                                Color32::from_rgb(45, 52, 68)
                            };

                            let card_bg = if item.enabled {
                                Color32::from_rgb(28, 35, 50)
                            } else {
                                Color32::from_rgb(19, 23, 32)
                            };

                            egui::Frame::NONE
                                .fill(card_bg)
                                .stroke(Stroke::new(
                                    if is_active { 2.2_f32 } else { 1.2_f32 },
                                    border_color,
                                ))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(egui::Margin::same(8))
                                .show(ui, |ui| {
                                    ui.set_width(card_w - 16.0);
                                    ui.vertical(|ui| {
                                        // Thumbnail box (16:9 -> 224 x 126)
                                        let thumb_size = Vec2::new(card_w - 16.0, 126.0);
                                        let (rect, thumb_resp) =
                                            ui.allocate_exact_size(thumb_size, Sense::click());

                                        ui.painter().rect_filled(
                                            rect,
                                            CornerRadius::same(6),
                                            Color32::from_rgb(13, 16, 23),
                                        );

                                        let mut dims_label = String::new();
                                        match self.thumbnails.get(&item.path) {
                                            Some(ThumbState::Ready { texture, orig_dims }) => {
                                                dims_label =
                                                    format!("{}×{}", orig_dims.0, orig_dims.1);
                                                let tex_size = texture.size_vec2();
                                                if tex_size.x > 0.0 && tex_size.y > 0.0 {
                                                    let scale = (rect.width() / tex_size.x)
                                                        .min(rect.height() / tex_size.y);
                                                    let draw_size = tex_size * scale;
                                                    let draw_rect = egui::Rect::from_center_size(
                                                        rect.center(),
                                                        draw_size,
                                                    );

                                                    // Visual brightness simulation directly on the thumbnail
                                                    let base_level =
                                                        if item.enabled { 255.0 } else { 135.0 };
                                                    let tint = if item.brightness < 0 {
                                                        let factor = (1.0
                                                            + (item.brightness as f32 / 100.0))
                                                            .clamp(0.0, 1.0);
                                                        let val =
                                                            (base_level * factor).round() as u8;
                                                        Color32::from_rgb(val, val, val)
                                                    } else {
                                                        Color32::from_rgb(
                                                            base_level as u8,
                                                            base_level as u8,
                                                            base_level as u8,
                                                        )
                                                    };

                                                    ui.painter().image(
                                                        texture.id(),
                                                        draw_rect,
                                                        egui::Rect::from_min_max(
                                                            egui::pos2(0.0, 0.0),
                                                            egui::pos2(1.0, 1.0),
                                                        ),
                                                        tint,
                                                    );

                                                    if item.brightness > 0 {
                                                        let b = (item.brightness as f32 / 100.0)
                                                            .clamp(0.0, 1.0);
                                                        let alpha = (b * 255.0).round() as u8;
                                                        ui.painter().rect_filled(
                                                            draw_rect,
                                                            CornerRadius::same(6),
                                                            Color32::from_rgba_unmultiplied(
                                                                255, 255, 255, alpha,
                                                            ),
                                                        );
                                                    }
                                                }
                                            }
                                            Some(ThumbState::Loading) | None => {
                                                ui.painter().text(
                                                    rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    "Loading preview...",
                                                    FontId::proportional(12.0),
                                                    Color32::from_gray(130),
                                                );
                                            }
                                            Some(ThumbState::Failed) => {
                                                ui.painter().text(
                                                    rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    if file_exists {
                                                        "Preview unavailable"
                                                    } else {
                                                        "Missing file"
                                                    },
                                                    FontId::proportional(12.0),
                                                    Color32::from_rgb(220, 110, 110),
                                                );
                                            }
                                        }

                                        // Active badge overlay (top-left)
                                        if is_active {
                                            let badge_rect = egui::Rect::from_min_size(
                                                rect.min + Vec2::new(6.0, 6.0),
                                                Vec2::new(82.0, 20.0),
                                            );
                                            ui.painter().rect_filled(
                                                badge_rect,
                                                CornerRadius::same(4),
                                                Color32::from_rgba_unmultiplied(0, 185, 145, 230),
                                            );
                                            ui.painter().text(
                                                badge_rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                "ACTIVE NOW",
                                                FontId::proportional(10.5),
                                                Color32::from_rgb(10, 15, 18),
                                            );
                                        }

                                        // Schedule corner badge overlay (top-right) for Day / Night
                                        match item.schedule {
                                            WallpaperSchedule::Day => {
                                                let b_size = Vec2::new(56.0, 20.0);
                                                let badge_rect = egui::Rect::from_min_size(
                                                    egui::pos2(
                                                        rect.right() - b_size.x - 6.0,
                                                        rect.top() + 6.0,
                                                    ),
                                                    b_size,
                                                );
                                                ui.painter().rect_filled(
                                                    badge_rect,
                                                    CornerRadius::same(4),
                                                    Color32::from_rgba_unmultiplied(
                                                        230, 175, 50, 230,
                                                    ),
                                                );
                                                ui.painter().text(
                                                    badge_rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    "☀ DAY",
                                                    FontId::proportional(10.0),
                                                    Color32::from_rgb(20, 15, 5),
                                                );
                                            }
                                            WallpaperSchedule::Night => {
                                                let b_size = Vec2::new(66.0, 20.0);
                                                let badge_rect = egui::Rect::from_min_size(
                                                    egui::pos2(
                                                        rect.right() - b_size.x - 6.0,
                                                        rect.top() + 6.0,
                                                    ),
                                                    b_size,
                                                );
                                                ui.painter().rect_filled(
                                                    badge_rect,
                                                    CornerRadius::same(4),
                                                    Color32::from_rgba_unmultiplied(
                                                        70, 92, 185, 235,
                                                    ),
                                                );
                                                ui.painter().text(
                                                    badge_rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    "🌙 NIGHT",
                                                    FontId::proportional(10.0),
                                                    Color32::from_rgb(235, 240, 255),
                                                );
                                            }
                                            WallpaperSchedule::Always => {}
                                        }

                                        // Clicking thumbnail toggles selection in rotation
                                        if thumb_resp
                                            .on_hover_text("Click to select / unselect for rotation")
                                            .clicked()
                                        {
                                            item.enabled = !item.enabled;
                                            any_toggled = true;
                                        }

                                        ui.add_space(6.0);

                                        // Filename
                                        let filename = item
                                            .path
                                            .file_name()
                                            .map(|n| n.to_string_lossy().to_string())
                                            .unwrap_or_else(|| item.path.display().to_string());

                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&filename)
                                                    .strong()
                                                    .color(if item.enabled {
                                                        Color32::from_gray(240)
                                                    } else {
                                                        Color32::from_gray(145)
                                                    }),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(item.path.display().to_string());

                                        // Controls row: Checkbox + Resolution + "Fade Now" + Remove
                                        ui.horizontal(|ui| {
                                            if ui
                                                .checkbox(&mut item.enabled, "In Rotation")
                                                .changed()
                                            {
                                                any_toggled = true;
                                            }

                                            if !dims_label.is_empty() {
                                                ui.label(
                                                    RichText::new(dims_label)
                                                        .small()
                                                        .color(Color32::from_gray(135)),
                                                );
                                            }

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .small_button("✕")
                                                        .on_hover_text("Remove from list")
                                                        .clicked()
                                                    {
                                                        remove_idx = Some(idx);
                                                    }
                                                    if ui
                                                        .small_button("▶")
                                                        .on_hover_text(
                                                            "Fade desktop to this wallpaper right now",
                                                        )
                                                        .clicked()
                                                    {
                                                        set_now_path = Some(item.path.clone());
                                                    }
                                                },
                                            );
                                        });

                                        // Day / Night / Always 3-way schedule selector
                                        ui.add_space(3.0);
                                        ui.horizontal(|ui| {
                                            let btn_w = ((card_w - 16.0) - 8.0) / 3.0;
                                            for (sched, label, active_bg, active_fg) in [
                                                (
                                                    WallpaperSchedule::Always,
                                                    "Always",
                                                    Color32::from_rgb(0, 145, 120),
                                                    Color32::from_rgb(240, 255, 250),
                                                ),
                                                (
                                                    WallpaperSchedule::Day,
                                                    "☀ Day",
                                                    Color32::from_rgb(185, 135, 32),
                                                    Color32::from_rgb(255, 250, 230),
                                                ),
                                                (
                                                    WallpaperSchedule::Night,
                                                    "🌙 Night",
                                                    Color32::from_rgb(65, 85, 175),
                                                    Color32::from_rgb(235, 242, 255),
                                                ),
                                            ] {
                                                let is_sel = item.schedule == sched;
                                                let btn = egui::Button::new(
                                                    RichText::new(label)
                                                        .small()
                                                        .strong()
                                                        .color(if is_sel {
                                                            active_fg
                                                        } else {
                                                            Color32::from_gray(155)
                                                        }),
                                                )
                                                .fill(if is_sel {
                                                    active_bg
                                                } else {
                                                    Color32::from_rgb(22, 27, 38)
                                                })
                                                .corner_radius(CornerRadius::same(5));

                                                if ui
                                                    .add_sized([btn_w, 20.0], btn)
                                                    .on_hover_text(match sched {
                                                        WallpaperSchedule::Always => {
                                                            "Show during both Day and Night"
                                                        }
                                                        WallpaperSchedule::Day => {
                                                            "Show only during Day hours"
                                                        }
                                                        WallpaperSchedule::Night => {
                                                            "Show only during Night hours"
                                                        }
                                                    })
                                                    .clicked()
                                                    && !is_sel
                                                {
                                                    item.schedule = sched;
                                                    any_toggled = true;
                                                }
                                            }
                                        });

                                        // Brightness adjustment row (-100% to +100%)
                                        ui.add_space(3.0);
                                        ui.horizontal(|ui| {
                                            let b_color = if item.brightness == 0 {
                                                Color32::from_gray(160)
                                            } else if item.brightness > 0 {
                                                Color32::from_rgb(255, 215, 80)
                                            } else {
                                                Color32::from_rgb(100, 165, 240)
                                            };
                                            ui.label(RichText::new("☀").color(b_color).strong());
                                            let s_resp = ui.add(
                                                egui::Slider::new(&mut item.brightness, -100..=100)
                                                    .suffix("%")
                                                    .show_value(true),
                                            );
                                            if s_resp.changed() {
                                                any_toggled = true;
                                            }
                                            if item.brightness != 0
                                                && ui
                                                    .small_button("↺")
                                                    .on_hover_text("Reset brightness to 0%")
                                                    .clicked()
                                            {
                                                item.brightness = 0;
                                                any_toggled = true;
                                            }
                                        });
                                    });
                                });

                            if (grid_pos + 1) % cols == 0 {
                                ui.end_row();
                            }
                        }
                    });
            });

        if let Some(idx) = remove_idx {
            self.config.wallpapers.remove(idx);
            any_toggled = true;
        }

        if any_toggled {
            self.maybe_auto_save();
        }

        if let Some(target) = set_now_path {
            if !is_daemon_running() {
                let _ = spawn_daemon_background();
                std::thread::sleep(Duration::from_millis(250));
            }
            let _ = send_ipc_command(&IpcCommand::SetWallpaper(target));
        }
    }
}

impl eframe::App for SlideshowApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_thumbnails(ctx);
        self.handle_dropped_files(ctx);

        if self.last_state_poll.elapsed() >= Duration::from_millis(250) {
            self.daemon_state = DaemonState::load();
            self.last_state_poll = Instant::now();
        }
        if self.last_power_poll.elapsed() >= Duration::from_secs(2) {
            self.on_battery = is_on_battery();
            self.last_power_poll = Instant::now();
        }

        egui::TopBottomPanel::top("top_header_panel")
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(18, 22, 32))
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                self.render_top_bar(ui, ctx);
            });

        egui::SidePanel::left("controls_sidebar")
            .resizable(true)
            .default_width(355.0)
            .width_range(315.0..=440.0)
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(20, 24, 34))
                    .inner_margin(egui::Margin::same(12)),
            )
            .show(ctx, |ui| {
                self.render_sidebar(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(Color32::from_rgb(15, 18, 26))
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ctx, |ui| {
                self.render_gallery(ui, ctx);
            });

        // Keep countdown bar smooth
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CachyOS Wallpaper Slideshow")
            .with_inner_size([1180.0, 760.0])
            .with_min_inner_size([840.0, 540.0])
            .with_app_id("cachyos-wallpaper-slideshow"),
        ..Default::default()
    };

    eframe::run_native(
        "CachyOS Wallpaper Slideshow",
        options,
        Box::new(|cc| Ok(Box::new(SlideshowApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}

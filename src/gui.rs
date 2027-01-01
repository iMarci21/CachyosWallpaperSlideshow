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

/// Obsidian & Electric Indigo dark palette — deep neutral-obsidian layers with hairline borders
/// and restrained semantic accents so photography remains the visual focal point.
mod palette {
    use eframe::egui::Color32;

    pub const CANVAS: Color32 = Color32::from_rgb(11, 13, 18);
    pub const SURFACE: Color32 = Color32::from_rgb(16, 19, 27);
    pub const CARD: Color32 = Color32::from_rgb(22, 26, 36);
    pub const CARD_ALT: Color32 = Color32::from_rgb(18, 22, 31);
    pub const INSET: Color32 = Color32::from_rgb(13, 16, 23);
    pub const HOVER: Color32 = Color32::from_rgb(31, 37, 52);
    pub const CONTROL: Color32 = Color32::from_rgb(27, 32, 46);

    pub const BORDER: Color32 = Color32::from_rgb(36, 43, 60);
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(54, 64, 90);

    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 248);
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(152, 162, 184);
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(98, 108, 132);

    pub const ACCENT: Color32 = Color32::from_rgb(108, 124, 255);
    pub const ACCENT_SOFT: Color32 = Color32::from_rgb(30, 36, 68);
    pub const ACCENT_TEXT: Color32 = Color32::from_rgb(186, 196, 255);

    pub const LIVE: Color32 = Color32::from_rgb(52, 211, 153);
    pub const LIVE_SOFT: Color32 = Color32::from_rgb(18, 44, 38);

    pub const AMBER: Color32 = Color32::from_rgb(245, 184, 65);
    pub const AMBER_SOFT: Color32 = Color32::from_rgb(48, 38, 20);
    pub const AMBER_TEXT: Color32 = Color32::from_rgb(255, 224, 150);

    pub const NIGHT: Color32 = Color32::from_rgb(129, 140, 248);
    pub const NIGHT_SOFT: Color32 = Color32::from_rgb(27, 31, 62);
    pub const NIGHT_TEXT: Color32 = Color32::from_rgb(208, 214, 255);

    pub const DANGER: Color32 = Color32::from_rgb(248, 113, 113);
    pub const DANGER_SOFT: Color32 = Color32::from_rgb(48, 24, 30);
    pub const DANGER_TEXT: Color32 = Color32::from_rgb(255, 196, 196);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarTab {
    Playback,
    Schedule,
    System,
}

impl SidebarTab {
    fn label(&self) -> &'static str {
        match self {
            SidebarTab::Playback => "Playback",
            SidebarTab::Schedule => "Schedule",
            SidebarTab::System => "System",
        }
    }
}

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
            ScheduleFilter::ActiveNow => "Active",
            ScheduleFilter::Always => "Always",
            ScheduleFilter::Day => "Day",
            ScheduleFilter::Night => "Night",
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
    transition_started_at: Option<Instant>,
    transition_wp: Option<PathBuf>,
    on_battery: bool,
    last_power_poll: Instant,
    systemd_autostart: bool,
    sidebar_tab: SidebarTab,
    inspected_path: Option<PathBuf>,
    inspector_dismissed: bool,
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

        if !is_daemon_running() {
            let _ = spawn_daemon_background();
        }

        let (thumb_tx, thumb_rx) = channel();
        let initial_state = DaemonState::load();
        let initial_inspected = initial_state
            .as_ref()
            .and_then(|s| s.current_wallpaper.clone())
            .filter(|p| config.wallpapers.iter().any(|w| &w.path == p))
            .or_else(|| config.wallpapers.first().map(|w| w.path.clone()));

        Self {
            config,
            saved_config,
            auto_save: false,
            status_toast: None,
            daemon_state: initial_state,
            last_state_poll: Instant::now() - Duration::from_secs(5),
            transition_started_at: None,
            transition_wp: None,
            on_battery: is_on_battery(),
            last_power_poll: Instant::now(),
            systemd_autostart: is_systemd_autostart_enabled(),
            sidebar_tab: SidebarTab::Playback,
            inspected_path: initial_inspected,
            inspector_dismissed: false,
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
        let mut style = (*ctx.style()).clone();
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style.spacing.combo_width = 160.0;
        style.spacing.slider_width = 140.0;

        let mut visuals = egui::Visuals::dark();
        visuals.window_fill = palette::CANVAS;
        visuals.panel_fill = palette::SURFACE;
        visuals.faint_bg_color = palette::CARD;
        visuals.extreme_bg_color = palette::INSET;

        visuals.selection.bg_fill = palette::ACCENT;
        visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_TEXT);

        let r = CornerRadius::same(7);
        visuals.widgets.noninteractive.bg_fill = palette::CARD;
        visuals.widgets.noninteractive.weak_bg_fill = palette::CARD_ALT;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
        visuals.widgets.noninteractive.corner_radius = r;

        visuals.widgets.inactive.bg_fill = palette::CONTROL;
        visuals.widgets.inactive.weak_bg_fill = palette::CONTROL;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
        visuals.widgets.inactive.corner_radius = r;

        visuals.widgets.hovered.bg_fill = palette::HOVER;
        visuals.widgets.hovered.weak_bg_fill = palette::HOVER;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
        visuals.widgets.hovered.corner_radius = r;

        visuals.widgets.active.bg_fill = palette::ACCENT;
        visuals.widgets.active.weak_bg_fill = palette::ACCENT;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_TEXT);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        visuals.widgets.active.corner_radius = r;

        visuals.widgets.open.bg_fill = palette::HOVER;
        visuals.widgets.open.weak_bg_fill = palette::HOVER;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette::TEXT_PRIMARY);
        visuals.widgets.open.corner_radius = r;

        visuals.window_stroke = Stroke::new(1.0_f32, palette::BORDER);
        visuals.window_corner_radius = CornerRadius::same(10);
        visuals.popup_shadow = egui::epaint::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(120),
        };

        style.visuals = visuals;
        ctx.set_style(style);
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
                "Applied · {active_now} active ({}) · {total_enabled} in rotation",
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
                let thumb = img.thumbnail(360, 202).to_rgba8();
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
                self.show_toast(format!("Added {added} wallpaper(s)"));
            }
        }
    }

    // -------------------------------------------------------------------------
    // Reusable Sleek UI Primitives
    // -------------------------------------------------------------------------

    fn card_frame() -> egui::Frame {
        egui::Frame::NONE
            .fill(palette::CARD)
            .stroke(Stroke::new(1.0_f32, palette::BORDER))
            .corner_radius(CornerRadius::same(11))
            .inner_margin(egui::Margin::same(14))
    }

    fn section_heading(ui: &mut egui::Ui, title: &str) {
        ui.label(
            RichText::new(title.to_uppercase())
                .font(FontId::proportional(10.5))
                .strong()
                .color(palette::TEXT_MUTED),
        );
    }

    fn paint_cover_thumbnail(
        ui: &egui::Ui,
        rect: egui::Rect,
        texture: &TextureHandle,
        brightness: i32,
        dimmed: bool,
        radius: u8,
    ) {
        let tex_size = texture.size_vec2();
        if tex_size.x <= 0.0 || tex_size.y <= 0.0 {
            return;
        }
        let tex_aspect = tex_size.x / tex_size.y;
        let box_aspect = rect.width() / rect.height().max(1.0);
        let uv = if tex_aspect > box_aspect {
            let keep = box_aspect / tex_aspect;
            let margin = (1.0 - keep) * 0.5;
            egui::Rect::from_min_max(egui::pos2(margin, 0.0), egui::pos2(1.0 - margin, 1.0))
        } else {
            let keep = tex_aspect / box_aspect;
            let margin = (1.0 - keep) * 0.5;
            egui::Rect::from_min_max(egui::pos2(0.0, margin), egui::pos2(1.0, 1.0 - margin))
        };

        let base_level = if dimmed { 140.0_f32 } else { 255.0_f32 };
        let tint = if brightness < 0 {
            let factor = (1.0 + (brightness as f32 / 100.0)).clamp(0.0, 1.0);
            let v = (base_level * factor).round() as u8;
            Color32::from_rgb(v, v, v)
        } else {
            let v = base_level as u8;
            Color32::from_rgb(v, v, v)
        };

        egui::Image::from_texture((texture.id(), rect.size()))
            .uv(uv)
            .tint(tint)
            .corner_radius(CornerRadius::same(radius))
            .paint_at(ui, rect);

        if brightness > 0 {
            let alpha = ((brightness as f32 / 100.0).clamp(0.0, 1.0) * 255.0).round() as u8;
            ui.painter().rect_filled(
                rect,
                CornerRadius::same(radius),
                Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
            );
        }
    }

    fn render_segmented<T: Copy + PartialEq>(
        ui: &mut egui::Ui,
        current: &mut T,
        options: &[(T, &str, Option<&str>)],
        height: f32,
    ) -> bool {
        let mut changed = false;
        let total_w = ui.available_width().max(120.0);
        let pad = 3.0_f32;
        let gap = 3.0_f32;
        let n = options.len().max(1) as f32;
        let seg_w = ((total_w - pad * 2.0 - gap * (n - 1.0)) / n).max(32.0);

        egui::Frame::NONE
            .fill(palette::INSET)
            .stroke(Stroke::new(1.0_f32, palette::BORDER))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::same(pad as i8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.horizontal(|ui| {
                    for &(val, lbl, tooltip) in options {
                        let selected = *current == val;
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(seg_w, height), Sense::click());
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() && !selected {
                            *current = val;
                            changed = true;
                        }

                        let bg = if selected {
                            palette::ACCENT_SOFT
                        } else if resp.hovered() {
                            palette::CARD
                        } else {
                            Color32::TRANSPARENT
                        };
                        let fg = if selected {
                            palette::ACCENT_TEXT
                        } else if resp.hovered() {
                            palette::TEXT_PRIMARY
                        } else {
                            palette::TEXT_SECONDARY
                        };

                        let painter = ui.painter();
                        if bg != Color32::TRANSPARENT {
                            painter.rect_filled(rect, CornerRadius::same(6), bg);
                        }
                        if selected {
                            painter.rect_stroke(
                                rect,
                                CornerRadius::same(6),
                                Stroke::new(1.0_f32, palette::ACCENT),
                                egui::StrokeKind::Inside,
                            );
                        }
                        painter.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            lbl,
                            FontId::proportional(12.0),
                            fg,
                        );
                        if let Some(tip) = tooltip {
                            resp.on_hover_text(tip);
                        }
                    }
                });
            });

        changed
    }

    fn render_toggle_row(
        ui: &mut egui::Ui,
        title: &str,
        subtitle: Option<&str>,
        value: &mut bool,
        accent_override: Option<(Color32, Color32, Color32)>,
        hover_text: &str,
    ) -> bool {
        let row_h = if subtitle.is_some() { 48.0_f32 } else { 38.0_f32 };
        let desired = Vec2::new(ui.available_width().max(180.0), row_h);
        let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
        let mut changed = false;
        if resp.clicked() {
            *value = !*value;
            changed = true;
            resp.mark_changed();
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        let hovered = resp.hovered();
        let (on_bg, on_border, on_track) = accent_override.unwrap_or((
            palette::ACCENT_SOFT,
            palette::ACCENT,
            palette::ACCENT,
        ));

        let (bg, border, track_col) = if *value {
            (
                if hovered {
                    on_bg.linear_multiply(1.18)
                } else {
                    on_bg
                },
                on_border,
                on_track,
            )
        } else {
            (
                if hovered {
                    palette::HOVER
                } else {
                    palette::INSET
                },
                if hovered {
                    palette::BORDER_STRONG
                } else {
                    palette::BORDER
                },
                Color32::from_rgb(52, 60, 82),
            )
        };

        let painter = ui.painter();
        let radius = CornerRadius::same(9);
        painter.rect_filled(rect, radius, bg);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(if *value { 1.15_f32 } else { 1.0_f32 }, border),
            egui::StrokeKind::Inside,
        );

        let title_col = if *value {
            palette::TEXT_PRIMARY
        } else {
            palette::TEXT_SECONDARY
        };
        if let Some(sub) = subtitle {
            painter.text(
                egui::pos2(rect.left() + 12.0, rect.center().y - 7.5),
                egui::Align2::LEFT_CENTER,
                title,
                FontId::proportional(13.0),
                title_col,
            );
            painter.text(
                egui::pos2(rect.left() + 12.0, rect.center().y + 8.5),
                egui::Align2::LEFT_CENTER,
                sub,
                FontId::proportional(11.0),
                palette::TEXT_MUTED,
            );
        } else {
            painter.text(
                egui::pos2(rect.left() + 12.0, rect.center().y),
                egui::Align2::LEFT_CENTER,
                title,
                FontId::proportional(13.0),
                title_col,
            );
        }

        // Animated capsule toggle switch
        let anim = ui.ctx().animate_bool_responsive(resp.id, *value);
        let track_w = 34.0_f32;
        let track_h = 18.0_f32;
        let track_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - 12.0 - track_w * 0.5, rect.center().y),
            Vec2::new(track_w, track_h),
        );
        painter.rect_filled(track_rect, CornerRadius::same(9), track_col);

        let knob_x = egui::lerp((track_rect.left() + 9.0)..=(track_rect.right() - 9.0), anim);
        let knob_col = if *value {
            Color32::from_rgb(248, 250, 255)
        } else {
            Color32::from_rgb(175, 184, 204)
        };
        painter.circle_filled(
            egui::pos2(knob_x, track_rect.center().y),
            6.5_f32,
            knob_col,
        );

        if !hover_text.is_empty() {
            resp.on_hover_text(hover_text);
        }
        changed
    }

    fn render_thin_progress(
        ui: &mut egui::Ui,
        progress: f32,
        color: Color32,
        leading_glow: bool,
    ) {
        let w = ui.available_width().max(60.0);
        let h = 5.0_f32;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(3), palette::INSET);

        let p = progress.clamp(0.0, 1.0);
        if p > 0.002 {
            let fill_w = (rect.width() * p).max(5.0);
            let fill = egui::Rect::from_min_size(rect.min, Vec2::new(fill_w, h));
            painter.rect_filled(fill, CornerRadius::same(3), color);

            // Subtle bright leading edge while actively transitioning for crisp 120 Hz motion feel
            if leading_glow && p < 0.995 {
                let tip_w = 18.0_f32.min(fill_w);
                let tip = egui::Rect::from_min_size(
                    egui::pos2(fill.right() - tip_w, rect.top()),
                    Vec2::new(tip_w, h),
                );
                painter.rect_filled(
                    tip,
                    CornerRadius::same(3),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 65),
                );
            }
        }
    }

    fn render_time_picker(ui: &mut egui::Ui, label: &str, color: Color32, minutes: &mut u16) -> bool {
        let mut h = (*minutes / 60) % 24;
        let mut m = *minutes % 60;
        let mut changed = false;

        egui::Frame::NONE
            .fill(palette::INSET)
            .stroke(Stroke::new(1.0_f32, palette::BORDER))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(label)
                            .font(FontId::proportional(11.0))
                            .strong()
                            .color(color),
                    );
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        let h_resp = ui.add(
                            egui::DragValue::new(&mut h)
                                .range(0..=23)
                                .speed(0.15)
                                .custom_formatter(|v, _| format!("{:02}", v.round() as u16)),
                        );
                        ui.label(RichText::new(":").strong().color(palette::TEXT_MUTED));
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
                });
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
        let bar_h = 12.0_f32;
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(bar_w, bar_h), Sense::hover());

        let painter = ui.painter();
        let night_col = Color32::from_rgb(38, 46, 94);
        let day_col = Color32::from_rgb(225, 168, 56);

        painter.rect_filled(rect, CornerRadius::same(6), night_col);

        let d = (day_start % 1440) as f32 / 1440.0;
        let n = (night_start % 1440) as f32 / 1440.0;
        if day_start == night_start {
            painter.rect_filled(rect, CornerRadius::same(6), day_col);
        } else if d < n {
            let day_rect = egui::Rect::from_min_max(
                egui::pos2(rect.left() + d * rect.width(), rect.top()),
                egui::pos2(rect.left() + n * rect.width(), rect.bottom()),
            );
            painter.rect_filled(day_rect, CornerRadius::same(4), day_col);
        } else {
            let r1 = egui::Rect::from_min_max(
                egui::pos2(rect.left() + d * rect.width(), rect.top()),
                egui::pos2(rect.right(), rect.bottom()),
            );
            let r2 = egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top()),
                egui::pos2(rect.left() + n * rect.width(), rect.bottom()),
            );
            painter.rect_filled(r1, CornerRadius::same(4), day_col);
            painter.rect_filled(r2, CornerRadius::same(4), day_col);
        }

        painter.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0_f32, palette::BORDER_STRONG),
            egui::StrokeKind::Inside,
        );

        let now_frac = (now_mins % 1440) as f32 / 1440.0;
        let now_x = rect.left() + now_frac * rect.width();
        painter.line_segment(
            [
                egui::pos2(now_x, rect.top() - 3.0),
                egui::pos2(now_x, rect.bottom() + 3.0),
            ],
            Stroke::new(2.2_f32, Color32::WHITE),
        );
        painter.circle_filled(egui::pos2(now_x, rect.center().y), 3.5_f32, palette::LIVE);

        resp.on_hover_text(format!(
            "Now: {}\nDay: {} – {}\nNight: {} – {}",
            format_time_hhmm(now_mins),
            format_time_hhmm(day_start),
            format_time_hhmm(night_start),
            format_time_hhmm(night_start),
            format_time_hhmm(day_start),
        ));

        let axis_h = 13.0_f32;
        let (axis_rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, axis_h), Sense::hover());
        for (frac, lbl, align) in [
            (0.0_f32, "00h", egui::Align2::LEFT_TOP),
            (0.25_f32, "06h", egui::Align2::CENTER_TOP),
            (0.5_f32, "12h", egui::Align2::CENTER_TOP),
            (0.75_f32, "18h", egui::Align2::CENTER_TOP),
            (1.0_f32, "24h", egui::Align2::RIGHT_TOP),
        ] {
            ui.painter().text(
                egui::pos2(
                    axis_rect.left() + frac * axis_rect.width(),
                    axis_rect.top() + 2.0,
                ),
                align,
                lbl,
                FontId::proportional(9.5),
                palette::TEXT_MUTED,
            );
        }
    }

    // -------------------------------------------------------------------------
    // Top Header Bar
    // -------------------------------------------------------------------------

    fn render_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            // Minimal geometric brand mark
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(22.0, 22.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(icon_rect, CornerRadius::same(6), palette::ACCENT_SOFT);
            p.rect_stroke(
                icon_rect,
                CornerRadius::same(6),
                Stroke::new(1.2_f32, palette::ACCENT),
                egui::StrokeKind::Inside,
            );
            p.circle_filled(
                icon_rect.center() + Vec2::new(-3.5, -2.5),
                2.5_f32,
                palette::AMBER,
            );
            p.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(icon_rect.left() + 4.0, icon_rect.center().y + 1.0),
                    egui::pos2(icon_rect.right() - 4.0, icon_rect.bottom() - 4.0),
                ),
                CornerRadius::same(2),
                palette::ACCENT,
            );

            ui.label(
                RichText::new("Wallpaper Studio")
                    .font(FontId::proportional(15.5))
                    .strong()
                    .color(palette::TEXT_PRIMARY),
            );

            ui.add_space(6.0);

            // Live status pill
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

            let (dot_col, status_label, pill_bg) = if !running {
                (palette::DANGER, "Stopped", palette::DANGER_SOFT)
            } else if paused {
                (palette::AMBER, "Paused", palette::AMBER_SOFT)
            } else if battery_paused {
                (palette::AMBER, "On Battery", palette::AMBER_SOFT)
            } else {
                (palette::LIVE, "Active", palette::LIVE_SOFT)
            };

            egui::Frame::NONE
                .fill(pill_bg)
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        let (dot_r, _) =
                            ui.allocate_exact_size(Vec2::new(7.0, 7.0), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 3.5_f32, dot_col);
                        ui.label(
                            RichText::new(status_label)
                                .font(FontId::proportional(11.5))
                                .strong()
                                .color(dot_col),
                        );
                    });
                });

            // Subtle Day/Night pill
            let now_mins = local_time_minutes();
            let period = self.config.period_for_minutes(now_mins);
            let (p_text, p_fg, p_bg) = match period {
                TimePeriod::Day => (
                    format!("☀ Day · {}", format_time_hhmm(now_mins)),
                    palette::AMBER_TEXT,
                    palette::AMBER_SOFT,
                ),
                TimePeriod::Night => (
                    format!("🌙 Night · {}", format_time_hhmm(now_mins)),
                    palette::NIGHT_TEXT,
                    palette::NIGHT_SOFT,
                ),
            };
            let period_resp = egui::Frame::NONE
                .fill(p_bg)
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(p_text)
                            .font(FontId::proportional(11.5))
                            .color(p_fg),
                    );
                })
                .response;
            period_resp.on_hover_text(format!(
                "Day: {} – {}\nNight: {} – {}",
                format_time_hhmm(self.config.day_start_minutes),
                format_time_hhmm(self.config.night_start_minutes),
                format_time_hhmm(self.config.night_start_minutes),
                format_time_hhmm(self.config.day_start_minutes),
            ));

            // Right-aligned primary actions
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Clean overflow menu for Stop & Quit (no giant red banner)
                ui.menu_button(
                    RichText::new("⋯")
                        .font(FontId::proportional(16.0))
                        .color(palette::TEXT_SECONDARY),
                    |ui| {
                        ui.set_min_width(190.0);
                        if ui
                            .button(
                                RichText::new("Stop Daemon & Quit")
                                    .color(palette::DANGER_TEXT)
                                    .strong(),
                            )
                            .clicked()
                        {
                            let _ = stop_daemon();
                            self.daemon_state = None;
                            ui.close_menu();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if self.daemon_state.is_some() {
                            if ui.button("Stop Background Daemon").clicked() {
                                let _ = stop_daemon();
                                self.daemon_state = None;
                                self.show_toast("Background daemon stopped");
                                ui.close_menu();
                            }
                        } else if ui.button("Start Background Daemon").clicked() {
                            self.save_and_notify_daemon(false);
                            let _ = spawn_daemon_background();
                            self.show_toast("Started background daemon");
                            ui.close_menu();
                        }
                    },
                )
                .response
                .on_hover_text("Daemon power options");

                // Save & Apply primary button
                let unsaved = self.has_unsaved_changes();
                let save_btn = egui::Button::new(
                    RichText::new(if unsaved { "Apply Changes" } else { "Saved" })
                        .font(FontId::proportional(12.5))
                        .strong()
                        .color(if unsaved {
                            Color32::WHITE
                        } else {
                            palette::TEXT_MUTED
                        }),
                )
                .fill(if unsaved {
                    palette::ACCENT
                } else {
                    palette::CONTROL
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if unsaved {
                        palette::ACCENT_TEXT
                    } else {
                        palette::BORDER
                    },
                ))
                .corner_radius(CornerRadius::same(7));

                if ui.add_sized([108.0, 28.0], save_btn).clicked() {
                    self.save_and_notify_daemon(true);
                }

                // Compact Auto-apply toggle pill
                let auto_btn = egui::Button::new(
                    RichText::new(if self.auto_save {
                        "Auto-apply: On"
                    } else {
                        "Auto-apply"
                    })
                    .font(FontId::proportional(11.5))
                    .color(if self.auto_save {
                        palette::ACCENT_TEXT
                    } else {
                        palette::TEXT_SECONDARY
                    }),
                )
                .fill(if self.auto_save {
                    palette::ACCENT_SOFT
                } else {
                    Color32::TRANSPARENT
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if self.auto_save {
                        palette::ACCENT
                    } else {
                        palette::BORDER
                    },
                ))
                .corner_radius(CornerRadius::same(7));
                if ui
                    .add_sized([92.0, 28.0], auto_btn)
                    .on_hover_text("Automatically save & notify daemon on every change")
                    .clicked()
                {
                    self.auto_save = !self.auto_save;
                    if self.auto_save && self.has_unsaved_changes() {
                        self.save_and_notify_daemon(false);
                    }
                }

                // Transient toast notification
                if let Some((msg, ts)) = &self.status_toast {
                    if ts.elapsed() < Duration::from_secs(4) {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(msg)
                                .font(FontId::proportional(11.5))
                                .color(palette::LIVE),
                        );
                    }
                }
            });
        });
    }

    // -------------------------------------------------------------------------
    // Left Sidebar: Always-Visible Hero + Clean Tabbed Settings
    // -------------------------------------------------------------------------

    fn render_now_playing_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let now_mins = local_time_minutes();
        let current_period = self.config.period_for_minutes(now_mins);

        Self::card_frame().show(ui, |ui| {
            if let Some(state) = self.daemon_state.clone() {
                let is_skipping = state.queued_target.is_some();
                let preview_path = state
                    .queued_target
                    .as_ref()
                    .or(state.current_wallpaper.as_ref());

                // Ensure thumbnail for the displayed/queued wallpaper is loaded immediately
                if let Some(p) = preview_path {
                    if p.is_file() {
                        self.request_thumbnail(p, ctx);
                    }
                }

                let preview_name = preview_path
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "None".to_string());
                let next_name = state
                    .next_wallpaper
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "None".to_string());

                let preview_brightness = preview_path
                    .map(|p| self.config.wallpaper_brightness(p))
                    .unwrap_or(0);

                // Top row: mini preview + title + up next (live-updates to queued target on rapid clicks)
                ui.horizontal(|ui| {
                    let thumb_sz = Vec2::new(76.0, 44.0);
                    let (t_rect, t_resp) = ui.allocate_exact_size(thumb_sz, Sense::click());
                    ui.painter()
                        .rect_filled(t_rect, CornerRadius::same(7), palette::INSET);
                    if let Some(p) = preview_path {
                        if let Some(ThumbState::Ready { texture, .. }) = self.thumbnails.get(p) {
                            Self::paint_cover_thumbnail(
                                ui,
                                t_rect,
                                texture,
                                preview_brightness,
                                false,
                                7,
                            );
                        }
                    }
                    ui.painter().rect_stroke(
                        t_rect,
                        CornerRadius::same(7),
                        Stroke::new(1.0_f32, palette::BORDER),
                        egui::StrokeKind::Inside,
                    );
                    if t_resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if t_resp
                        .on_hover_text(if is_skipping {
                            "Inspect landing wallpaper"
                        } else {
                            "Inspect active wallpaper"
                        })
                        .clicked()
                    {
                        if let Some(p) = preview_path {
                            self.inspected_path = Some(p.clone());
                            self.inspector_dismissed = false;
                        }
                    }

                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        let (eyebrow, eyebrow_col) = if is_skipping {
                            let tag = if state.queued_skips > 1 {
                                format!("LANDING ON  ·  +{}", state.queued_skips)
                            } else {
                                "SKIPPING TO".to_string()
                            };
                            (tag, palette::ACCENT_TEXT)
                        } else if state.transitioning {
                            ("TRANSITIONING".to_string(), palette::LIVE)
                        } else {
                            ("NOW PLAYING".to_string(), palette::TEXT_MUTED)
                        };
                        ui.label(
                            RichText::new(eyebrow)
                                .font(FontId::proportional(9.5))
                                .strong()
                                .color(eyebrow_col),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&preview_name)
                                    .font(FontId::proportional(13.0))
                                    .strong()
                                    .color(palette::TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Next · {next_name}"))
                                    .font(FontId::proportional(11.0))
                                    .color(palette::TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    });
                });

                ui.add_space(10.0);

                // Countdown label + sleek thin progress bar
                let rem = state.remaining_secs();
                let total_cycle = state.cycle_duration_ms as f64 / 1000.0;
                let prog = if state.transitioning {
                    let fade_secs = self.config.fade_duration_secs.max(0.2);
                    let elapsed = self
                        .transition_started_at
                        .map(|t| t.elapsed().as_secs_f32())
                        .unwrap_or(0.0);
                    let raw = (elapsed / fade_secs).clamp(0.0, 1.0);
                    // Smooth quintic easing synchronized with the desktop crossfade
                    raw * raw * raw * (raw * (raw * 6.0 - 15.0) + 10.0)
                } else if is_skipping {
                    0.12
                } else if state.paused || state.battery_paused {
                    0.0
                } else {
                    state.progress_fraction()
                };

                let (status_left, status_right, bar_col) = if is_skipping {
                    let right = if state.queued_skips > 1 {
                        format!("{} skips merged", state.queued_skips)
                    } else {
                        String::new()
                    };
                    let left = if state.transitioning {
                        "Fading · jumping next".to_string()
                    } else {
                        "Jumping directly...".to_string()
                    };
                    (left, right, palette::ACCENT)
                } else if state.transitioning {
                    ("Transitioning...".to_string(), String::new(), palette::LIVE)
                } else if state.paused {
                    ("Rotation paused".to_string(), String::new(), palette::AMBER)
                } else if state.battery_paused {
                    (
                        "Paused on battery".to_string(),
                        String::new(),
                        palette::AMBER,
                    )
                } else if state.active_rotation_count == 0 {
                    (
                        if current_period == TimePeriod::Day {
                            "No Day wallpapers".to_string()
                        } else {
                            "No Night wallpapers".to_string()
                        },
                        String::new(),
                        palette::AMBER,
                    )
                } else {
                    (
                        format!("Next in {}", format_duration_human(rem)),
                        format!("{} cycle", format_duration_human(total_cycle)),
                        palette::ACCENT,
                    )
                };

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(status_left)
                            .font(FontId::proportional(11.5))
                            .color(if is_skipping {
                                palette::ACCENT_TEXT
                            } else {
                                palette::TEXT_SECONDARY
                            }),
                    );
                    if !status_right.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(status_right)
                                    .font(FontId::proportional(10.5))
                                    .color(palette::TEXT_MUTED),
                            );
                        });
                    }
                });
                ui.add_space(4.0);
                Self::render_thin_progress(ui, prog, bar_col, state.transitioning);

                ui.add_space(10.0);

                // Clean equal-width transport controls
                let avail = ui.available_width();
                let gap = 6.0_f32;
                let prev_w = 42.0_f32;
                let pause_w = ((avail - prev_w - gap * 2.0) * 0.42).max(74.0);
                let next_w = (avail - prev_w - pause_w - gap * 2.0).max(96.0);

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if ui
                        .add_sized([prev_w, 32.0], egui::Button::new("⏮"))
                        .on_hover_text("Previous wallpaper (rapid clicks coalesce)")
                        .clicked()
                    {
                        let _ = send_ipc_command(&IpcCommand::Prev);
                        self.last_state_poll = Instant::now() - Duration::from_secs(1);
                        ctx.request_repaint();
                    }

                    let pause_lbl = if state.paused {
                        "▶ Resume"
                    } else {
                        "⏸ Pause"
                    };
                    if ui
                        .add_sized([pause_w, 32.0], egui::Button::new(pause_lbl))
                        .clicked()
                    {
                        let _ = send_ipc_command(&IpcCommand::TogglePause);
                        self.config.paused = !state.paused;
                        self.saved_config.paused = self.config.paused;
                        self.last_state_poll = Instant::now() - Duration::from_secs(1);
                        ctx.request_repaint();
                    }

                    let next_label = if state.queued_skips > 0 {
                        format!("Fade Next (+{}) ⏭", state.queued_skips)
                    } else {
                        "Fade Next ⏭".to_string()
                    };
                    let next_btn = egui::Button::new(
                        RichText::new(next_label)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(palette::ACCENT)
                    .stroke(Stroke::new(1.0_f32, palette::ACCENT_TEXT));
                    if ui
                        .add_sized([next_w, 32.0], next_btn)
                        .on_hover_text("Skip to next wallpaper (rapid clicks jump straight to the final target)")
                        .clicked()
                    {
                        if self.has_unsaved_changes() {
                            self.save_and_notify_daemon(false);
                        }
                        let _ = send_ipc_command(&IpcCommand::Next);
                        self.last_state_poll = Instant::now() - Duration::from_secs(1);
                        ctx.request_repaint();
                    }
                });
            } else {
                ui.label(
                    RichText::new("Slideshow Daemon Stopped")
                        .font(FontId::proportional(13.5))
                        .strong()
                        .color(palette::TEXT_PRIMARY),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Start the background daemon to enable smooth Wayland crossfades.")
                        .font(FontId::proportional(11.5))
                        .color(palette::TEXT_MUTED),
                );
                ui.add_space(10.0);
                let start_btn = egui::Button::new(
                    RichText::new("▶ Start Background Daemon")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(palette::ACCENT);
                if ui
                    .add_sized([ui.available_width(), 34.0], start_btn)
                    .clicked()
                {
                    self.save_and_notify_daemon(false);
                    let _ = spawn_daemon_background();
                    self.show_toast("Started background daemon");
                }
            }
        });
    }

    fn render_playback_tab(&mut self, ui: &mut egui::Ui) {
        // Card 1: Timing & Jitter
        Self::card_frame().show(ui, |ui| {
            Self::section_heading(ui, "Switch Interval");
            ui.add_space(8.0);

            let mut unit = self.config.interval_unit;
            if Self::render_segmented(
                ui,
                &mut unit,
                &[
                    (TimeUnit::Seconds, TimeUnit::Seconds.as_str(), None),
                    (TimeUnit::Minutes, TimeUnit::Minutes.as_str(), None),
                    (TimeUnit::Hours, TimeUnit::Hours.as_str(), None),
                ],
                24.0,
            ) {
                let old_secs = self.config.base_interval_secs();
                let old_jitter_secs = self.config.jitter_secs();
                self.config.interval_unit = unit;
                self.config.interval_value =
                    ((old_secs / unit.multiplier_secs()) * 10.0).round() / 10.0;
                if self.config.interval_value <= 0.1 {
                    self.config.interval_value = 1.0;
                }
                self.config.jitter_value =
                    ((old_jitter_secs / unit.multiplier_secs()) * 10.0).round() / 10.0;
                self.maybe_auto_save();
            }

            ui.add_space(10.0);
            let suffix = self.config.interval_unit.short_suffix();
            let range = self.config.interval_unit.slider_range();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Every")
                        .font(FontId::proportional(12.0))
                        .color(palette::TEXT_SECONDARY),
                );
                ui.spacing_mut().slider_width = (ui.available_width() - 78.0).max(90.0);
                let s = ui.add(
                    egui::Slider::new(&mut self.config.interval_value, range)
                        .step_by(0.5)
                        .show_value(false),
                );
                let d = ui.add(
                    egui::DragValue::new(&mut self.config.interval_value)
                        .speed(0.5)
                        .range(0.1..=10000.0)
                        .suffix(format!(" {suffix}")),
                );
                if s.changed() || d.changed() {
                    self.maybe_auto_save();
                }
            });

            ui.add_space(10.0);
            if Self::render_toggle_row(
                ui,
                "Randomize Interval",
                None,
                &mut self.config.randomize_interval,
                None,
                "Adds or subtracts a random jitter offset each cycle so switches feel organic.",
            ) {
                self.maybe_auto_save();
            }

            if self.config.randomize_interval {
                ui.add_space(8.0);
                let max_jitter = self
                    .config
                    .interval_unit
                    .jitter_slider_max(self.config.interval_value);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("± Jitter")
                            .font(FontId::proportional(12.0))
                            .color(palette::TEXT_SECONDARY),
                    );
                    ui.spacing_mut().slider_width = (ui.available_width() - 78.0).max(90.0);
                    let j_s = ui.add(
                        egui::Slider::new(&mut self.config.jitter_value, 0.0..=max_jitter)
                            .step_by(0.25)
                            .show_value(false),
                    );
                    let j_d = ui.add(
                        egui::DragValue::new(&mut self.config.jitter_value)
                            .speed(0.25)
                            .range(0.0..=10000.0)
                            .suffix(format!(" {suffix}")),
                    );
                    if j_s.changed() || j_d.changed() {
                        self.maybe_auto_save();
                    }
                });
            }

            let (min_s, max_s) = self.config.interval_bounds_secs();
            ui.add_space(8.0);
            let summary = if (max_s - min_s).abs() < 0.5 {
                format!("Fixed cadence · every {}", format_duration_human(min_s))
            } else {
                format!(
                    "Window · {} to {}",
                    format_duration_human(min_s),
                    format_duration_human(max_s)
                )
            };
            ui.label(
                RichText::new(summary)
                    .font(FontId::proportional(11.0))
                    .color(palette::ACCENT_TEXT),
            );
        });

        ui.add_space(10.0);

        // Card 2: Transitions & Scaling
        Self::card_frame().show(ui, |ui| {
            Self::section_heading(ui, "Transitions & Display");
            ui.add_space(8.0);

            if Self::render_segmented(
                ui,
                &mut self.config.order_mode,
                &[
                    (OrderMode::Shuffle, "Shuffle", Some(OrderMode::Shuffle.as_str())),
                    (
                        OrderMode::Sequential,
                        "Sequential",
                        Some(OrderMode::Sequential.as_str()),
                    ),
                ],
                24.0,
            ) {
                self.maybe_auto_save();
            }

            ui.add_space(10.0);
            ui.label(
                RichText::new("Fade Style")
                    .font(FontId::proportional(12.0))
                    .color(palette::TEXT_SECONDARY),
            );
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let random_btn_w = 78.0_f32;
                let combo_w = (ui.available_width() - random_btn_w - 8.0).max(120.0);
                egui::ComboBox::from_id_salt("fade_style_combo")
                    .width(combo_w)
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
                let r_btn = egui::Button::new(
                    RichText::new("Random")
                        .font(FontId::proportional(12.0))
                        .strong()
                        .color(if is_random {
                            palette::ACCENT_TEXT
                        } else {
                            palette::TEXT_SECONDARY
                        }),
                )
                .fill(if is_random {
                    palette::ACCENT_SOFT
                } else {
                    palette::CONTROL
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if is_random {
                        palette::ACCENT
                    } else {
                        palette::BORDER
                    },
                ));
                if ui
                    .add_sized([random_btn_w, 24.0], r_btn)
                    .on_hover_text("Randomly pick one of the available fade styles each transition")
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

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Duration")
                        .font(FontId::proportional(12.0))
                        .color(palette::TEXT_SECONDARY),
                );
                ui.spacing_mut().slider_width = (ui.available_width() - 72.0).max(90.0);
                let fs = ui.add(
                    egui::Slider::new(&mut self.config.fade_duration_secs, 0.5..=5.0)
                        .step_by(0.1)
                        .show_value(false),
                );
                let fd = ui.add(
                    egui::DragValue::new(&mut self.config.fade_duration_secs)
                        .speed(0.1)
                        .range(0.5..=10.0)
                        .suffix(" s"),
                );
                if fs.changed() || fd.changed() {
                    self.maybe_auto_save();
                }
            });

            ui.add_space(10.0);
            ui.label(
                RichText::new("Scaling Mode")
                    .font(FontId::proportional(12.0))
                    .color(palette::TEXT_SECONDARY),
            );
            ui.add_space(2.0);
            if Self::render_segmented(
                ui,
                &mut self.config.scaling_mode,
                &[
                    (ScalingMode::Zoom, "Zoom", Some(ScalingMode::Zoom.as_str())),
                    (ScalingMode::Fit, "Fit", Some(ScalingMode::Fit.as_str())),
                    (
                        ScalingMode::Stretch,
                        "Stretch",
                        Some(ScalingMode::Stretch.as_str()),
                    ),
                ],
                24.0,
            ) {
                self.maybe_auto_save();
            }
        });
    }

    fn render_schedule_tab(&mut self, ui: &mut egui::Ui) {
        let now_mins = local_time_minutes();
        let current_period = self.config.period_for_minutes(now_mins);

        Self::card_frame().show(ui, |ui| {
            Self::section_heading(ui, "Day & Night Window");
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "Assign wallpapers to Day, Night, or Always in the inspector. Pools switch automatically.",
                )
                .font(FontId::proportional(11.5))
                .color(palette::TEXT_MUTED),
            );
            ui.add_space(10.0);

            let mut changed = false;
            ui.columns(2, |cols| {
                if Self::render_time_picker(
                    &mut cols[0],
                    "☀ DAY STARTS",
                    palette::AMBER,
                    &mut self.config.day_start_minutes,
                ) {
                    changed = true;
                }
                if Self::render_time_picker(
                    &mut cols[1],
                    "🌙 NIGHT STARTS",
                    palette::NIGHT,
                    &mut self.config.night_start_minutes,
                ) {
                    changed = true;
                }
            });
            if changed {
                self.maybe_auto_save();
            }

            ui.add_space(12.0);
            Self::paint_day_night_timeline(
                ui,
                self.config.day_start_minutes,
                self.config.night_start_minutes,
                now_mins,
            );

            // Pool breakdown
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

            ui.add_space(8.0);
            ui.columns(2, |cols| {
                egui::Frame::NONE
                    .fill(palette::AMBER_SOFT)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(&mut cols[0], |ui| {
                        ui.label(
                            RichText::new(format!("{day_pool}"))
                                .font(FontId::proportional(18.0))
                                .strong()
                                .color(palette::AMBER),
                        );
                        ui.label(
                            RichText::new(format!("Day pool ({day_only} + {always_cnt})"))
                                .font(FontId::proportional(10.5))
                                .color(palette::AMBER_TEXT),
                        );
                    });

                egui::Frame::NONE
                    .fill(palette::NIGHT_SOFT)
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(&mut cols[1], |ui| {
                        ui.label(
                            RichText::new(format!("{night_pool}"))
                                .font(FontId::proportional(18.0))
                                .strong()
                                .color(palette::NIGHT),
                        );
                        ui.label(
                            RichText::new(format!("Night pool ({night_only} + {always_cnt})"))
                                .font(FontId::proportional(10.5))
                                .color(palette::NIGHT_TEXT),
                        );
                    });
            });

            if active_pool == 0 && (day_only + night_only + always_cnt) > 0 {
                ui.add_space(8.0);
                egui::Frame::NONE
                    .fill(palette::DANGER_SOFT)
                    .stroke(Stroke::new(1.0_f32, palette::DANGER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 7))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "No selected wallpapers match {} right now.",
                                current_period.as_str()
                            ))
                            .font(FontId::proportional(11.5))
                            .color(palette::DANGER_TEXT),
                        );
                    });
            }
        });
    }

    fn render_system_tab(&mut self, ui: &mut egui::Ui) {
        Self::card_frame().show(ui, |ui| {
            Self::section_heading(ui, "Power & Session");
            ui.add_space(10.0);

            let on_bat = self
                .daemon_state
                .as_ref()
                .map(|s| s.battery_paused || self.on_battery)
                .unwrap_or(self.on_battery);

            let active_battery = self.config.pause_on_battery && on_bat;
            let bat_sub = if active_battery {
                "Active now · running on battery"
            } else if on_bat {
                "Currently on battery power"
            } else {
                "Currently on AC power"
            };
            let bat_accent = if active_battery {
                Some((palette::AMBER_SOFT, palette::AMBER, palette::AMBER))
            } else {
                None
            };
            if Self::render_toggle_row(
                ui,
                "Pause Timer on Battery",
                Some(bat_sub),
                &mut self.config.pause_on_battery,
                bat_accent,
                "Automatically pauses the rotation timer while discharging. Manual Next/Prev fades still work.",
            ) {
                self.maybe_auto_save();
            }

            ui.add_space(8.0);
            let mut autostart = self.systemd_autostart;
            if Self::render_toggle_row(
                ui,
                "Autostart on Login",
                Some("Systemd graphical-session user service"),
                &mut autostart,
                None,
                "Start the background slideshow daemon automatically when logging into COSMIC.",
            ) {
                if let Err(err) = set_systemd_autostart(autostart) {
                    self.show_toast(format!("Systemd error: {err}"));
                } else {
                    self.systemd_autostart = autostart;
                    self.show_toast(if autostart {
                        "Enabled login autostart"
                    } else {
                        "Disabled login autostart"
                    });
                }
            }

            ui.add_space(8.0);
            if Self::render_toggle_row(
                ui,
                "Auto-apply Changes",
                Some("Save & notify daemon immediately"),
                &mut self.auto_save,
                None,
                "Apply edits automatically without clicking Apply Changes.",
            ) && self.auto_save
                && self.has_unsaved_changes()
            {
                self.save_and_notify_daemon(false);
            }

            if let Some(state) = &self.daemon_state {
                ui.add_space(12.0);
                egui::Frame::NONE
                    .fill(palette::INSET)
                    .stroke(Stroke::new(1.0_f32, palette::BORDER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("RENDER BACKEND")
                                .font(FontId::proportional(9.5))
                                .strong()
                                .color(palette::TEXT_MUTED),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new(&state.backend_info)
                                .font(FontId::proportional(11.0))
                                .color(palette::TEXT_SECONDARY),
                        );
                    });

                ui.add_space(10.0);
                let stop_btn = egui::Button::new(
                    RichText::new("Stop Background Daemon")
                        .font(FontId::proportional(12.0))
                        .strong()
                        .color(palette::DANGER_TEXT),
                )
                .fill(palette::DANGER_SOFT)
                .stroke(Stroke::new(1.0_f32, palette::DANGER));
                if ui
                    .add_sized([ui.available_width(), 32.0], stop_btn)
                    .clicked()
                {
                    let _ = stop_daemon();
                    self.daemon_state = None;
                    self.show_toast("Background daemon stopped");
                }
            }
        });
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.render_now_playing_card(ui, ctx);
                ui.add_space(12.0);

                // Clean 3-tab selector eliminates scrolling wall-of-settings
                Self::render_segmented(
                    ui,
                    &mut self.sidebar_tab,
                    &[
                        (SidebarTab::Playback, SidebarTab::Playback.label(), None),
                        (SidebarTab::Schedule, SidebarTab::Schedule.label(), None),
                        (SidebarTab::System, SidebarTab::System.label(), None),
                    ],
                    28.0,
                );

                ui.add_space(10.0);
                match self.sidebar_tab {
                    SidebarTab::Playback => self.render_playback_tab(ui),
                    SidebarTab::Schedule => self.render_schedule_tab(ui),
                    SidebarTab::System => self.render_system_tab(ui),
                }
            });
    }

    // -------------------------------------------------------------------------
    // Main Gallery + Docked Bottom Inspector
    // -------------------------------------------------------------------------

    fn render_gallery(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let current_period = self.config.current_time_period();
        let total_count = self.config.wallpapers.len();
        let selected_count = self.config.wallpapers.iter().filter(|w| w.enabled).count();
        let active_now_count = self
            .config
            .wallpapers
            .iter()
            .filter(|w| w.enabled && w.schedule.matches_period(current_period))
            .count();

        // Row 1: Library Title + Pool Stats (left) | + Add & Actions menus (right)
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Library")
                    .font(FontId::proportional(17.0))
                    .strong()
                    .color(palette::TEXT_PRIMARY),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!(
                    "{selected_count}/{total_count} selected  ·  {active_now_count} active ({})",
                    current_period.as_str()
                ))
                .font(FontId::proportional(12.0))
                .color(palette::TEXT_MUTED),
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Consolidated Actions menu
                let mut batch_schedule: Option<WallpaperSchedule> = None;
                ui.menu_button(
                    RichText::new("Actions ▾")
                        .font(FontId::proportional(12.0))
                        .color(palette::TEXT_SECONDARY),
                    |ui| {
                        ui.set_min_width(185.0);
                        if ui.button("Select All").clicked() {
                            for w in &mut self.config.wallpapers {
                                w.enabled = true;
                            }
                            self.maybe_auto_save();
                            ui.close_menu();
                        }
                        if ui.button("Unselect All").clicked() {
                            for w in &mut self.config.wallpapers {
                                w.enabled = false;
                            }
                            self.maybe_auto_save();
                            ui.close_menu();
                        }
                        if ui.button("Invert Selection").clicked() {
                            for w in &mut self.config.wallpapers {
                                w.enabled = !w.enabled;
                            }
                            self.maybe_auto_save();
                            ui.close_menu();
                        }
                        ui.separator();
                        ui.label(
                            RichText::new("Assign selected to:")
                                .font(FontId::proportional(10.5))
                                .color(palette::TEXT_MUTED),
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
                        ui.separator();
                        if ui
                            .button(
                                RichText::new("Remove Unselected from List")
                                    .color(palette::DANGER_TEXT),
                            )
                            .clicked()
                        {
                            let before = self.config.wallpapers.len();
                            self.config.wallpapers.retain(|w| w.enabled);
                            let removed = before.saturating_sub(self.config.wallpapers.len());
                            self.maybe_auto_save();
                            self.show_toast(format!("Removed {removed} unselected item(s)"));
                            ui.close_menu();
                        }
                    },
                );

                if let Some(sched) = batch_schedule {
                    let mut count = 0usize;
                    for w in &mut self.config.wallpapers {
                        if w.enabled {
                            w.schedule = sched;
                            count += 1;
                        }
                    }
                    self.maybe_auto_save();
                    self.show_toast(format!("Assigned {count} photo(s) to {}", sched.as_str()));
                }

                // Consolidated + Add menu
                ui.menu_button(
                    RichText::new("+ Add")
                        .font(FontId::proportional(12.5))
                        .strong()
                        .color(palette::ACCENT_TEXT),
                    |ui| {
                        ui.set_min_width(195.0);
                        if ui.button("Add Photos...").clicked() {
                            let start_dir = dirs::download_dir()
                                .or_else(dirs::picture_dir)
                                .unwrap_or_else(|| PathBuf::from("/home"));
                            if let Some(files) = rfd::FileDialog::new()
                                .set_directory(start_dir)
                                .add_filter(
                                    "Images",
                                    &[
                                        "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff",
                                        "pnm",
                                    ],
                                )
                                .pick_files()
                            {
                                let added = self.config.add_paths(files);
                                self.maybe_auto_save();
                                self.show_toast(format!("Added {added} photo(s)"));
                            }
                            ui.close_menu();
                        }
                        if ui.button("Add Folder...").clicked() {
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
                                self.show_toast(format!("Added {added} photo(s) from folder"));
                            }
                            ui.close_menu();
                        }
                        if ui.button("Import COSMIC Wallpapers").clicked() {
                            let added = self.config.import_cosmic_wallpapers();
                            self.maybe_auto_save();
                            self.show_toast(format!("Imported {added} COSMIC wallpaper(s)"));
                            ui.close_menu();
                        }
                    },
                );
            });
        });

        ui.add_space(8.0);

        // Row 2: Clean Filter Pills (left) + Selected-Only Pill + Search Input (right)
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            for filt in [
                ScheduleFilter::All,
                ScheduleFilter::ActiveNow,
                ScheduleFilter::Always,
                ScheduleFilter::Day,
                ScheduleFilter::Night,
            ] {
                let sel = self.schedule_filter == filt;
                let pill = egui::Button::new(
                    RichText::new(filt.label())
                        .font(FontId::proportional(11.5))
                        .color(if sel {
                            palette::ACCENT_TEXT
                        } else {
                            palette::TEXT_SECONDARY
                        }),
                )
                .fill(if sel {
                    palette::ACCENT_SOFT
                } else {
                    palette::CARD_ALT
                })
                .stroke(Stroke::new(
                    1.0_f32,
                    if sel {
                        palette::ACCENT
                    } else {
                        palette::BORDER
                    },
                ))
                .corner_radius(CornerRadius::same(12));

                if ui.add(pill).clicked() {
                    self.schedule_filter = filt;
                }
            }

            ui.add_space(6.0);
            let sel_only = self.filter_only_selected;
            let sel_pill = egui::Button::new(
                RichText::new("In Rotation")
                    .font(FontId::proportional(11.5))
                    .color(if sel_only {
                        palette::LIVE
                    } else {
                        palette::TEXT_SECONDARY
                    }),
            )
            .fill(if sel_only {
                palette::LIVE_SOFT
            } else {
                palette::CARD_ALT
            })
            .stroke(Stroke::new(
                1.0_f32,
                if sel_only {
                    palette::LIVE
                } else {
                    palette::BORDER
                },
            ))
            .corner_radius(CornerRadius::same(12));
            if ui.add(sel_pill).clicked() {
                self.filter_only_selected = !self.filter_only_selected;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !self.search_query.is_empty() && ui.small_button("✕").clicked() {
                    self.search_query.clear();
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .hint_text("Search wallpapers...")
                        .desired_width(185.0),
                );
            });
        });

        ui.add_space(10.0);

        if self.config.wallpapers.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("No wallpapers in your library yet")
                            .font(FontId::proportional(16.0))
                            .strong()
                            .color(palette::TEXT_SECONDARY),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "Click \"+ Add\" above or drag & drop photos and folders anywhere into this window.",
                        )
                        .font(FontId::proportional(12.5))
                        .color(palette::TEXT_MUTED),
                    );
                });
            });
            return;
        }

        let current_active_path = self
            .daemon_state
            .as_ref()
            .and_then(|s| s.current_wallpaper.clone());
        let queued_target_path = self
            .daemon_state
            .as_ref()
            .and_then(|s| s.queued_target.clone());
        let queued_skips = self
            .daemon_state
            .as_ref()
            .map(|s| s.queued_skips)
            .unwrap_or(0);

        // Auto-sync inspected item if previously unset or removed
        if !self.inspector_dismissed {
            let valid = self
                .inspected_path
                .as_ref()
                .map(|p| self.config.wallpapers.iter().any(|w| &w.path == p))
                .unwrap_or(false);
            if !valid {
                self.inspected_path = current_active_path
                    .clone()
                    .filter(|p| self.config.wallpapers.iter().any(|w| &w.path == p))
                    .or_else(|| self.config.wallpapers.first().map(|w| w.path.clone()));
            }
        }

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

        for &idx in &visible_indices {
            let path = self.config.wallpapers[idx].path.clone();
            self.request_thumbnail(&path, ctx);
        }

        // Reserve space at the bottom for the sleek docked Inspector bar when open
        let inspector_idx = if self.inspector_dismissed {
            None
        } else {
            self.inspected_path
                .as_ref()
                .and_then(|p| self.config.wallpapers.iter().position(|w| &w.path == p))
        };
        let inspector_reserve = if inspector_idx.is_some() { 96.0_f32 } else { 0.0_f32 };
        let grid_max_h = (ui.available_height() - inspector_reserve).max(140.0);

        let mut remove_idx: Option<usize> = None;
        let mut set_now_path: Option<PathBuf> = None;
        let mut any_changed = false;

        if visible_indices.is_empty() {
            ui.allocate_ui(Vec2::new(ui.available_width(), grid_max_h), |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("No wallpapers match your current filter.")
                            .font(FontId::proportional(14.0))
                            .color(palette::TEXT_MUTED),
                    );
                });
            });
        } else {
            egui::ScrollArea::vertical()
                .max_height(grid_max_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let avail_w = (ui.available_width() - 8.0).max(220.0);
                    let min_card_w = 235.0_f32;
                    let spacing = 14.0_f32;
                    let cols = ((avail_w + spacing) / (min_card_w + spacing))
                        .floor()
                        .max(1.0) as usize;
                    let card_w = ((avail_w - spacing * (cols.saturating_sub(1) as f32))
                        / cols as f32)
                        .floor()
                        .max(185.0);
                    let thumb_w = (card_w - 12.0).max(160.0);
                    let thumb_h = (thumb_w * 9.0 / 16.0).round();

                    egui::Grid::new("wallpaper_cards_grid_v2")
                        .spacing(Vec2::new(spacing, spacing))
                        .show(ui, |ui| {
                            for (grid_pos, &idx) in visible_indices.iter().enumerate() {
                                let item = &mut self.config.wallpapers[idx];
                                let is_active =
                                    current_active_path.as_ref() == Some(&item.path);
                                let is_queued_target =
                                    queued_target_path.as_ref() == Some(&item.path);
                                let is_inspected =
                                    self.inspected_path.as_ref() == Some(&item.path)
                                        && !self.inspector_dismissed;
                                let file_exists = item.path.is_file();

                                let border_col = if is_active {
                                    palette::LIVE
                                } else if is_inspected {
                                    palette::BORDER_STRONG
                                } else if item.enabled {
                                    palette::BORDER_STRONG
                                } else {
                                    palette::BORDER
                                };
                                let border_w = if is_active {
                                    1.8_f32
                                } else {
                                    1.0_f32
                                };

                                egui::Frame::NONE
                                    .fill(if is_inspected {
                                        Color32::from_rgb(26, 31, 45)
                                    } else {
                                        palette::CARD
                                    })
                                    .stroke(Stroke::new(border_w, border_col))
                                    .corner_radius(CornerRadius::same(11))
                                    .inner_margin(egui::Margin::same(6))
                                    .show(ui, |ui| {
                                        ui.set_width(thumb_w);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 6.0;

                                            // Photo-first 16:9 cover thumbnail
                                            let (rect, thumb_resp) = ui.allocate_exact_size(
                                                Vec2::new(thumb_w, thumb_h),
                                                Sense::click(),
                                            );
                                            let painter = ui.painter();
                                            painter.rect_filled(
                                                rect,
                                                CornerRadius::same(8),
                                                palette::INSET,
                                            );

                                            let mut dims_label = String::new();
                                            match self.thumbnails.get(&item.path) {
                                                Some(ThumbState::Ready { texture, orig_dims }) => {
                                                    dims_label =
                                                        format!("{}×{}", orig_dims.0, orig_dims.1);
                                                    Self::paint_cover_thumbnail(
                                                        ui,
                                                        rect,
                                                        texture,
                                                        item.brightness,
                                                        !item.enabled,
                                                        8,
                                                    );
                                                }
                                                Some(ThumbState::Loading) | None => {
                                                    painter.text(
                                                        rect.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "Loading...",
                                                        FontId::proportional(11.5),
                                                        palette::TEXT_MUTED,
                                                    );
                                                }
                                                Some(ThumbState::Failed) => {
                                                    painter.text(
                                                        rect.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        if file_exists {
                                                            "Preview unavailable"
                                                        } else {
                                                            "Missing file"
                                                        },
                                                        FontId::proportional(11.5),
                                                        palette::DANGER,
                                                    );
                                                }
                                            }

                                            // Top-left clickable rotation toggle circle
                                            let check_rect = egui::Rect::from_min_size(
                                                rect.min + Vec2::new(8.0, 8.0),
                                                Vec2::new(22.0, 22.0),
                                            );
                                            let check_resp = ui.interact(
                                                check_rect,
                                                ui.make_persistent_id(("rot_chk", idx)),
                                                Sense::click(),
                                            );
                                            let card_hovered =
                                                thumb_resp.hovered() || check_resp.hovered();

                                            if check_resp.hovered() {
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if check_resp.clicked() {
                                                item.enabled = !item.enabled;
                                                any_changed = true;
                                            }

                                            if item.enabled || card_hovered {
                                                let c_fill = if item.enabled {
                                                    palette::ACCENT
                                                } else {
                                                    Color32::from_rgba_unmultiplied(15, 18, 26, 195)
                                                };
                                                let c_stroke = if item.enabled {
                                                    palette::ACCENT_TEXT
                                                } else {
                                                    palette::TEXT_SECONDARY
                                                };
                                                ui.painter().circle_filled(
                                                    check_rect.center(),
                                                    10.0_f32,
                                                    c_fill,
                                                );
                                                ui.painter().circle_stroke(
                                                    check_rect.center(),
                                                    10.0_f32,
                                                    Stroke::new(1.2_f32, c_stroke),
                                                );
                                                if item.enabled {
                                                    ui.painter().text(
                                                        check_rect.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        "✓",
                                                        FontId::proportional(11.5),
                                                        Color32::WHITE,
                                                    );
                                                }
                                            }

                                            // Top-right compact status pills (LIVE / Day / Night / brightness)
                                            let mut pill_right = rect.right() - 8.0;
                                            let pill_top = rect.top() + 8.0;
                                            let paint_badge = |ui: &egui::Ui,
                                                               right_edge: &mut f32,
                                                               text: &str,
                                                               bg: Color32,
                                                               fg: Color32| {
                                                let w = (text.chars().count() as f32 * 6.2 + 14.0)
                                                    .max(36.0);
                                                let b_rect = egui::Rect::from_min_size(
                                                    egui::pos2(*right_edge - w, pill_top),
                                                    Vec2::new(w, 19.0),
                                                );
                                                ui.painter().rect_filled(
                                                    b_rect,
                                                    CornerRadius::same(9),
                                                    bg,
                                                );
                                                ui.painter().text(
                                                    b_rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    text,
                                                    FontId::proportional(9.8),
                                                    fg,
                                                );
                                                *right_edge -= w + 5.0;
                                            };

                                            if is_queued_target {
                                                let q_lbl = if queued_skips > 1 {
                                                    format!("TARGET +{queued_skips}")
                                                } else {
                                                    "TARGET".to_string()
                                                };
                                                paint_badge(
                                                    ui,
                                                    &mut pill_right,
                                                    &q_lbl,
                                                    Color32::from_rgba_unmultiplied(
                                                        92, 108, 245, 240,
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            }
                                            if is_active {
                                                paint_badge(
                                                    ui,
                                                    &mut pill_right,
                                                    "LIVE",
                                                    Color32::from_rgba_unmultiplied(
                                                        22, 163, 118, 235,
                                                    ),
                                                    Color32::WHITE,
                                                );
                                            }
                                            match item.schedule {
                                                WallpaperSchedule::Day => paint_badge(
                                                    ui,
                                                    &mut pill_right,
                                                    "DAY",
                                                    Color32::from_rgba_unmultiplied(
                                                        215, 155, 42, 230,
                                                    ),
                                                    Color32::from_rgb(20, 14, 4),
                                                ),
                                                WallpaperSchedule::Night => paint_badge(
                                                    ui,
                                                    &mut pill_right,
                                                    "NIGHT",
                                                    Color32::from_rgba_unmultiplied(
                                                        74, 86, 196, 230,
                                                    ),
                                                    Color32::WHITE,
                                                ),
                                                WallpaperSchedule::Always => {}
                                            }
                                            if item.brightness != 0 {
                                                let b_lbl = format!("{:+}%", item.brightness);
                                                paint_badge(
                                                    ui,
                                                    &mut pill_right,
                                                    &b_lbl,
                                                    Color32::from_rgba_unmultiplied(14, 17, 24, 210),
                                                    if item.brightness > 0 {
                                                        palette::AMBER_TEXT
                                                    } else {
                                                        palette::ACCENT_TEXT
                                                    },
                                                );
                                            }

                                            // Bottom-right quick "Fade Now" floating play pill on hover
                                            let play_rect = egui::Rect::from_min_size(
                                                egui::pos2(rect.right() - 34.0, rect.bottom() - 30.0),
                                                Vec2::new(26.0, 22.0),
                                            );
                                            let play_resp = ui.interact(
                                                play_rect,
                                                ui.make_persistent_id(("fade_now_btn", idx)),
                                                Sense::click(),
                                            );
                                            if card_hovered || play_resp.hovered() {
                                                if play_resp.hovered() {
                                                    ui.ctx().set_cursor_icon(
                                                        egui::CursorIcon::PointingHand,
                                                    );
                                                }
                                                let p_bg = if play_resp.hovered() {
                                                    palette::ACCENT
                                                } else {
                                                    Color32::from_rgba_unmultiplied(15, 18, 28, 215)
                                                };
                                                ui.painter().rect_filled(
                                                    play_rect,
                                                    CornerRadius::same(7),
                                                    p_bg,
                                                );
                                                ui.painter().text(
                                                    play_rect.center(),
                                                    egui::Align2::CENTER_CENTER,
                                                    "▶",
                                                    FontId::proportional(10.5),
                                                    Color32::WHITE,
                                                );
                                            }
                                            if play_resp
                                                .on_hover_text("Fade desktop to this wallpaper now")
                                                .clicked()
                                            {
                                                set_now_path = Some(item.path.clone());
                                            }

                                            // Clicking thumbnail selects it in the bottom Inspector;
                                            // double-clicking fades immediately!
                                            if thumb_resp.hovered() {
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if thumb_resp.double_clicked() {
                                                set_now_path = Some(item.path.clone());
                                            } else if thumb_resp.clicked() {
                                                self.inspected_path = Some(item.path.clone());
                                                self.inspector_dismissed = false;
                                            }
                                            thumb_resp.on_hover_text(
                                                "Click to edit brightness & schedule · Double-click to fade now",
                                            );

                                            // Single clean footer row: filename + resolution
                                            let filename = item
                                                .path
                                                .file_name()
                                                .map(|n| n.to_string_lossy().to_string())
                                                .unwrap_or_else(|| item.path.display().to_string());

                                            ui.horizontal(|ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&filename)
                                                            .font(FontId::proportional(12.0))
                                                            .color(if item.enabled {
                                                                palette::TEXT_PRIMARY
                                                            } else {
                                                                palette::TEXT_MUTED
                                                            }),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(item.path.display().to_string());

                                                if !dims_label.is_empty() {
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.label(
                                                                RichText::new(dims_label)
                                                                    .font(FontId::proportional(
                                                                        10.0,
                                                                    ))
                                                                    .color(palette::TEXT_MUTED),
                                                            );
                                                        },
                                                    );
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
        }

        // Sleek Docked Bottom Wallpaper Inspector Bar (single clean editing surface)
        if let Some(idx) = inspector_idx {
            ui.add_space(10.0);
            let item = &mut self.config.wallpapers[idx];
            let filename = item
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| item.path.display().to_string());

            egui::Frame::NONE
                .fill(palette::CARD)
                .stroke(Stroke::new(1.0_f32, palette::BORDER_STRONG))
                .corner_radius(CornerRadius::same(11))
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        // Mini live-tinted preview
                        let preview_sz = Vec2::new(82.0, 48.0);
                        let (p_rect, _) = ui.allocate_exact_size(preview_sz, Sense::hover());
                        ui.painter()
                            .rect_filled(p_rect, CornerRadius::same(7), palette::INSET);
                        if let Some(ThumbState::Ready { texture, .. }) =
                            self.thumbnails.get(&item.path)
                        {
                            Self::paint_cover_thumbnail(
                                ui,
                                p_rect,
                                texture,
                                item.brightness,
                                false,
                                7,
                            );
                        }

                        ui.add_space(6.0);

                        // Middle: title + controls on two neat lines
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&filename)
                                            .font(FontId::proportional(13.0))
                                            .strong()
                                            .color(palette::TEXT_PRIMARY),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(item.path.display().to_string());

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .small_button("✕")
                                            .on_hover_text("Hide inspector")
                                            .clicked()
                                        {
                                            self.inspector_dismissed = true;
                                        }
                                        let del_btn = egui::Button::new(
                                            RichText::new("Remove")
                                                .font(FontId::proportional(11.0))
                                                .color(palette::DANGER_TEXT),
                                        )
                                        .fill(palette::DANGER_SOFT)
                                        .stroke(Stroke::new(1.0_f32, palette::DANGER));
                                        if ui
                                            .add(del_btn)
                                            .on_hover_text(
                                                "Remove from slideshow list (keeps file on disk)",
                                            )
                                            .clicked()
                                        {
                                            remove_idx = Some(idx);
                                        }

                                        let fade_btn = egui::Button::new(
                                            RichText::new("▶ Fade Now")
                                                .font(FontId::proportional(11.5))
                                                .strong()
                                                .color(Color32::WHITE),
                                        )
                                        .fill(palette::ACCENT);
                                        if ui.add(fade_btn).clicked() {
                                            set_now_path = Some(item.path.clone());
                                        }
                                    },
                                );
                            });

                            ui.horizontal_wrapped(|ui| {
                                // In Rotation toggle pill
                                let rot_btn = egui::Button::new(
                                    RichText::new(if item.enabled {
                                        "✓ In Rotation"
                                    } else {
                                        "Off Rotation"
                                    })
                                    .font(FontId::proportional(11.5))
                                    .color(if item.enabled {
                                        palette::LIVE
                                    } else {
                                        palette::TEXT_MUTED
                                    }),
                                )
                                .fill(if item.enabled {
                                    palette::LIVE_SOFT
                                } else {
                                    palette::INSET
                                })
                                .stroke(Stroke::new(
                                    1.0_f32,
                                    if item.enabled {
                                        palette::LIVE
                                    } else {
                                        palette::BORDER
                                    },
                                ));
                                if ui.add(rot_btn).clicked() {
                                    item.enabled = !item.enabled;
                                    any_changed = true;
                                }

                                ui.add_space(6.0);

                                // Compact 3-way schedule pills
                                for (sched, lbl, active_bg, active_border, active_fg) in [
                                    (
                                        WallpaperSchedule::Always,
                                        "Always",
                                        palette::ACCENT_SOFT,
                                        palette::ACCENT,
                                        palette::ACCENT_TEXT,
                                    ),
                                    (
                                        WallpaperSchedule::Day,
                                        "☀ Day",
                                        palette::AMBER_SOFT,
                                        palette::AMBER,
                                        palette::AMBER_TEXT,
                                    ),
                                    (
                                        WallpaperSchedule::Night,
                                        "🌙 Night",
                                        palette::NIGHT_SOFT,
                                        palette::NIGHT,
                                        palette::NIGHT_TEXT,
                                    ),
                                ] {
                                    let sel = item.schedule == sched;
                                    let b = egui::Button::new(
                                        RichText::new(lbl)
                                            .font(FontId::proportional(11.0))
                                            .color(if sel {
                                                active_fg
                                            } else {
                                                palette::TEXT_MUTED
                                            }),
                                    )
                                    .fill(if sel { active_bg } else { palette::INSET })
                                    .stroke(Stroke::new(
                                        1.0_f32,
                                        if sel { active_border } else { palette::BORDER },
                                    ));
                                    if ui.add(b).clicked() && !sel {
                                        item.schedule = sched;
                                        any_changed = true;
                                    }
                                }

                                ui.add_space(8.0);

                                // Brightness slider
                                let b_col = if item.brightness == 0 {
                                    palette::TEXT_SECONDARY
                                } else if item.brightness > 0 {
                                    palette::AMBER
                                } else {
                                    palette::ACCENT_TEXT
                                };
                                ui.label(
                                    RichText::new("Brightness")
                                        .font(FontId::proportional(11.5))
                                        .color(b_col),
                                );
                                ui.spacing_mut().slider_width = 125.0;
                                if ui
                                    .add(
                                        egui::Slider::new(&mut item.brightness, -100..=100)
                                            .suffix("%")
                                            .show_value(true),
                                    )
                                    .changed()
                                {
                                    any_changed = true;
                                }
                                if item.brightness != 0
                                    && ui
                                        .small_button("↺")
                                        .on_hover_text("Reset brightness to 0%")
                                        .clicked()
                                {
                                    item.brightness = 0;
                                    any_changed = true;
                                }
                            });
                        });
                    });
                });
        }

        if let Some(idx) = remove_idx {
            let removed_path = self.config.wallpapers.remove(idx).path;
            if self.inspected_path.as_ref() == Some(&removed_path) {
                self.inspected_path = self.config.wallpapers.first().map(|w| w.path.clone());
            }
            any_changed = true;
        }

        if any_changed {
            self.maybe_auto_save();
        }

        if let Some(target) = set_now_path {
            if self.has_unsaved_changes() {
                self.save_and_notify_daemon(false);
            }
            if !is_daemon_running() {
                let _ = spawn_daemon_background();
                std::thread::sleep(Duration::from_millis(250));
            }
            let _ = send_ipc_command(&IpcCommand::SetWallpaper(target));
            self.last_state_poll = Instant::now() - Duration::from_secs(1);
            ctx.request_repaint();
        }
    }
}

impl eframe::App for SlideshowApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_thumbnails(ctx);
        self.handle_dropped_files(ctx);

        let fast_poll = self
            .daemon_state
            .as_ref()
            .map(|s| s.transitioning || s.queued_target.is_some())
            .unwrap_or(false);
        let poll_interval = if fast_poll {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(250)
        };

        if self.last_state_poll.elapsed() >= poll_interval {
            self.daemon_state = DaemonState::load();
            self.last_state_poll = Instant::now();
            if let Some(state) = &self.daemon_state {
                if state.transitioning {
                    if self.transition_started_at.is_none()
                        || self.transition_wp != state.current_wallpaper
                    {
                        self.transition_started_at = Some(Instant::now());
                        self.transition_wp = state.current_wallpaper.clone();
                    }
                } else {
                    self.transition_started_at = None;
                    self.transition_wp = None;
                }
            } else {
                self.transition_started_at = None;
                self.transition_wp = None;
            }
        }
        if self.last_power_poll.elapsed() >= Duration::from_secs(2) {
            self.on_battery = is_on_battery();
            self.last_power_poll = Instant::now();
        }

        egui::TopBottomPanel::top("top_header_panel")
            .frame(
                egui::Frame::NONE
                    .fill(palette::SURFACE)
                    .stroke(Stroke::new(1.0_f32, palette::BORDER))
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                self.render_top_bar(ui, ctx);
            });

        egui::SidePanel::left("controls_sidebar")
            .resizable(true)
            .default_width(332.0)
            .width_range(305.0..=410.0)
            .frame(
                egui::Frame::NONE
                    .fill(palette::SURFACE)
                    .stroke(Stroke::new(1.0_f32, palette::BORDER))
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ctx, |ui| {
                self.render_sidebar(ui, ctx);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(palette::CANVAS)
                    .inner_margin(egui::Margin::same(16)),
            )
            .show(ctx, |ui| {
                self.render_gallery(ui, ctx);
            });

        let is_animating = self
            .daemon_state
            .as_ref()
            .map(|s| s.transitioning || s.queued_target.is_some())
            .unwrap_or(false);
        if is_animating {
            // Repaint at full native display VSync (120 Hz) while animating the transition bar
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

pub fn run_gui() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Wallpaper Studio — CachyOS Slideshow")
            .with_inner_size([1220.0, 780.0])
            .with_min_inner_size([880.0, 560.0])
            .with_app_id("cachyos-wallpaper-slideshow"),
        ..Default::default()
    };

    eframe::run_native(
        "Wallpaper Studio",
        options,
        Box::new(|cc| Ok(Box::new(SlideshowApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}

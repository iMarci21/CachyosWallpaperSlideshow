use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, ImageEncoder};
use rand::Rng;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static RENDERED_WALLPAPER_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeUnit {
    Seconds,
    Minutes,
    Hours,
}

impl TimeUnit {
    pub fn as_str(&self) -> &'static str {
        match self {
            TimeUnit::Seconds => "Seconds",
            TimeUnit::Minutes => "Minutes",
            TimeUnit::Hours => "Hours",
        }
    }

    pub fn short_suffix(&self) -> &'static str {
        match self {
            TimeUnit::Seconds => "s",
            TimeUnit::Minutes => "min",
            TimeUnit::Hours => "hr",
        }
    }

    pub fn multiplier_secs(&self) -> f64 {
        match self {
            TimeUnit::Seconds => 1.0,
            TimeUnit::Minutes => 60.0,
            TimeUnit::Hours => 3600.0,
        }
    }

    pub fn slider_range(&self) -> std::ops::RangeInclusive<f64> {
        match self {
            TimeUnit::Seconds => 3.0..=300.0,
            TimeUnit::Minutes => 0.5..=120.0,
            TimeUnit::Hours => 0.25..=24.0,
        }
    }

    pub fn jitter_slider_max(&self, base_value: f64) -> f64 {
        match self {
            TimeUnit::Seconds => base_value.max(10.0),
            TimeUnit::Minutes => base_value.max(5.0),
            TimeUnit::Hours => base_value.max(2.0),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderMode {
    Shuffle,
    Sequential,
}

impl OrderMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            OrderMode::Shuffle => "Shuffle (Random)",
            OrderMode::Sequential => "Sequential",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FadeStyle {
    #[default]
    Crossfade,
    CenterExpand,
    SoftWipe,
    Random,
}

impl FadeStyle {
    pub const CONCRETE_STYLES: [FadeStyle; 3] = [
        FadeStyle::Crossfade,
        FadeStyle::CenterExpand,
        FadeStyle::SoftWipe,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            FadeStyle::Crossfade => "Smooth Crossfade (Full Screen)",
            FadeStyle::CenterExpand => "Center Expand (Radial Fade)",
            FadeStyle::SoftWipe => "Soft Directional Wipe (Left → Right)",
            FadeStyle::Random => "Random (Pick Each Transition)",
        }
    }

    /// Resolves `FadeStyle::Random` to one of the concrete fade styles at random;
    /// concrete styles return themselves unchanged.
    pub fn resolve_for_transition(self) -> FadeStyle {
        match self {
            FadeStyle::Random => {
                let mut rng = rand::thread_rng();
                let idx = rng.gen_range(0..Self::CONCRETE_STYLES.len());
                Self::CONCRETE_STYLES[idx]
            }
            other => other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScalingMode {
    Zoom,
    Fit,
    Stretch,
}

impl ScalingMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScalingMode::Zoom => "Zoom (Fill & Crop)",
            ScalingMode::Fit => "Fit (Letterbox)",
            ScalingMode::Stretch => "Stretch",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimePeriod {
    Day,
    Night,
}

impl TimePeriod {
    pub fn as_str(&self) -> &'static str {
        match self {
            TimePeriod::Day => "Day",
            TimePeriod::Night => "Night",
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            TimePeriod::Day => "☀",
            TimePeriod::Night => "🌙",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WallpaperSchedule {
    #[default]
    Always,
    Day,
    Night,
}

impl WallpaperSchedule {
    pub fn as_str(&self) -> &'static str {
        match self {
            WallpaperSchedule::Always => "Always",
            WallpaperSchedule::Day => "Day",
            WallpaperSchedule::Night => "Night",
        }
    }

    pub fn matches_period(&self, period: TimePeriod) -> bool {
        match self {
            WallpaperSchedule::Always => true,
            WallpaperSchedule::Day => period == TimePeriod::Day,
            WallpaperSchedule::Night => period == TimePeriod::Night,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WallpaperItem {
    pub path: PathBuf,
    pub enabled: bool,
    #[serde(default)]
    pub brightness: i32,
    #[serde(default)]
    pub schedule: WallpaperSchedule,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SlideshowConfig {
    pub wallpapers: Vec<WallpaperItem>,
    pub interval_value: f64,
    pub interval_unit: TimeUnit,
    pub randomize_interval: bool,
    pub jitter_value: f64,
    pub order_mode: OrderMode,
    pub fade_style: FadeStyle,
    pub fade_duration_secs: f32,
    pub scaling_mode: ScalingMode,
    pub paused: bool,
    pub pause_on_battery: bool,
    pub sync_cosmic_config: bool,
    /// Local time in minutes from midnight when Day starts (default: 07:00 = 420)
    pub day_start_minutes: u16,
    /// Local time in minutes from midnight when Night starts (default: 20:00 = 1200)
    pub night_start_minutes: u16,
}

impl Default for SlideshowConfig {
    fn default() -> Self {
        let mut wallpapers = Vec::new();
        for path in discover_cosmic_wallpapers() {
            wallpapers.push(WallpaperItem {
                path,
                enabled: true,
                brightness: 0,
                schedule: WallpaperSchedule::Always,
            });
        }
        Self {
            wallpapers,
            interval_value: 5.0,
            interval_unit: TimeUnit::Minutes,
            randomize_interval: true,
            jitter_value: 1.0,
            order_mode: OrderMode::Shuffle,
            fade_style: FadeStyle::Crossfade,
            fade_duration_secs: 2.5,
            scaling_mode: ScalingMode::Zoom,
            paused: false,
            pause_on_battery: false,
            sync_cosmic_config: true,
            day_start_minutes: 7 * 60,
            night_start_minutes: 20 * 60,
        }
    }
}

impl SlideshowConfig {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("cachyos-wallpaper-slideshow")
    }

    pub fn config_path() -> PathBuf {
        Self::config_dir().join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(data) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<Self>(&data) {
                cfg.sanitize();
                return cfg;
            }
        }
        let default_cfg = Self::default();
        let _ = default_cfg.save();
        default_cfg
    }

    pub fn save(&self) -> Result<()> {
        let dir = Self::config_dir();
        fs::create_dir_all(&dir).context("Failed to create config directory")?;
        let tmp_path = dir.join("config.json.tmp");
        let data = serde_json::to_string_pretty(self)?;
        fs::write(&tmp_path, data).context("Failed to write temporary config file")?;
        fs::rename(&tmp_path, Self::config_path()).context("Failed to finalize config file")?;
        Ok(())
    }

    pub fn sanitize(&mut self) {
        if self.interval_value <= 0.0 || !self.interval_value.is_finite() {
            self.interval_value = 1.0;
        }
        if self.jitter_value < 0.0 || !self.jitter_value.is_finite() {
            self.jitter_value = 0.0;
        }
        self.fade_duration_secs = self.fade_duration_secs.clamp(0.5, 10.0);
        self.day_start_minutes %= 1440;
        self.night_start_minutes %= 1440;
        for w in &mut self.wallpapers {
            w.brightness = w.brightness.clamp(-100, 100);
        }
    }

    pub fn period_for_minutes(&self, now_minutes: u16) -> TimePeriod {
        let now = now_minutes % 1440;
        let day = self.day_start_minutes % 1440;
        let night = self.night_start_minutes % 1440;
        if day == night {
            return TimePeriod::Day;
        }
        if day < night {
            if now >= day && now < night {
                TimePeriod::Day
            } else {
                TimePeriod::Night
            }
        } else if now >= day || now < night {
            TimePeriod::Day
        } else {
            TimePeriod::Night
        }
    }

    pub fn current_time_period(&self) -> TimePeriod {
        self.period_for_minutes(local_time_minutes())
    }

    pub fn wallpaper_brightness(&self, path: &Path) -> i32 {
        self.wallpapers
            .iter()
            .find(|w| w.path == path)
            .map(|w| w.brightness)
            .unwrap_or(0)
            .clamp(-100, 100)
    }

    pub fn base_interval_secs(&self) -> f64 {
        (self.interval_value * self.interval_unit.multiplier_secs()).max(1.0)
    }

    pub fn jitter_secs(&self) -> f64 {
        if self.randomize_interval {
            (self.jitter_value * self.interval_unit.multiplier_secs()).max(0.0)
        } else {
            0.0
        }
    }

    pub fn interval_bounds_secs(&self) -> (f64, f64) {
        let base = self.base_interval_secs();
        let jitter = self.jitter_secs();
        let min_s = (base - jitter).max(1.0);
        let max_s = (base + jitter).max(min_s);
        (min_s, max_s)
    }

    pub fn sample_next_duration(&self) -> Duration {
        let (min_s, max_s) = self.interval_bounds_secs();
        if (max_s - min_s).abs() < f64::EPSILON {
            Duration::from_secs_f64(min_s)
        } else {
            let mut rng = rand::thread_rng();
            let sampled = rng.gen_range(min_s..=max_s);
            Duration::from_secs_f64(sampled)
        }
    }

    pub fn enabled_wallpapers(&self) -> Vec<PathBuf> {
        self.wallpapers
            .iter()
            .filter(|w| w.enabled && w.path.is_file())
            .map(|w| w.path.clone())
            .collect()
    }

    pub fn enabled_wallpapers_for_period(&self, period: TimePeriod) -> Vec<PathBuf> {
        self.wallpapers
            .iter()
            .filter(|w| w.enabled && w.schedule.matches_period(period) && w.path.is_file())
            .map(|w| w.path.clone())
            .collect()
    }

    pub fn add_paths<I: IntoIterator<Item = PathBuf>>(&mut self, paths: I) -> usize {
        let existing: HashSet<PathBuf> = self.wallpapers.iter().map(|w| w.path.clone()).collect();
        let mut added = 0;
        for path in paths {
            let canonical = fs::canonicalize(&path).unwrap_or(path);
            if is_supported_image(&canonical) && !existing.contains(&canonical) {
                if !self.wallpapers.iter().any(|w| w.path == canonical) {
                    self.wallpapers.push(WallpaperItem {
                        path: canonical,
                        enabled: true,
                        brightness: 0,
                        schedule: WallpaperSchedule::Always,
                    });
                    added += 1;
                }
            }
        }
        added
    }

    pub fn import_cosmic_wallpapers(&mut self) -> usize {
        let cosmic_paths = discover_cosmic_wallpapers();
        self.add_paths(cosmic_paths)
    }
}

/// Returns the current local time of day as minutes since midnight (0..1440),
/// honoring the system timezone and DST via POSIX `localtime_r`.
pub fn local_time_minutes() -> u16 {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let res = unsafe { libc::localtime_r(&now_secs, &mut tm) };
    if !res.is_null() {
        let hours = tm.tm_hour.clamp(0, 23) as u16;
        let mins = tm.tm_min.clamp(0, 59) as u16;
        hours * 60 + mins
    } else {
        ((now_secs / 60).rem_euclid(1440)) as u16
    }
}

pub fn format_time_hhmm(minutes: u16) -> String {
    let m = minutes % 1440;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// Checks `/sys/class/power_supply` to determine whether the host is currently running on
/// system battery power (`status == "Discharging"`). Ignores peripheral batteries (`scope == "Device"`).
pub fn is_on_battery() -> bool {
    is_on_battery_in_dir(Path::new("/sys/class/power_supply"))
}

pub fn is_on_battery_in_dir(power_supply_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(power_supply_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(ps_type) = fs::read_to_string(dir.join("type")) else {
            continue;
        };
        if !ps_type.trim().eq_ignore_ascii_case("battery") {
            continue;
        }
        // Ignore peripheral device batteries (e.g. wireless mice, keyboards, styluses)
        if let Ok(scope) = fs::read_to_string(dir.join("scope")) {
            if scope.trim().eq_ignore_ascii_case("device") {
                continue;
            }
        }
        if let Ok(status) = fs::read_to_string(dir.join("status")) {
            if status.trim().eq_ignore_ascii_case("discharging") {
                return true;
            }
        }
    }
    false
}

pub fn is_supported_image(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "tif" | "tiff" | "pnm" | "ico"
    )
}

pub fn collect_images_from_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_supported_image(&path) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// Atomically writes a COSMIC config key file using a `.atomicwrite*` temp filename in the
/// same directory, matching `cosmic-config`'s own convention so its inotify watcher ignores
/// the temporary file and never observes a truncated config file.
fn atomic_write_cosmic_file(path: &Path, content: &str) -> Result<()> {
    let parent = path
        .parent()
        .context("COSMIC config file path has no parent directory")?;
    fs::create_dir_all(parent)?;
    let seq = RENDERED_WALLPAPER_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".atomicwrite-cachyos-slideshow-{}-{seq}",
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, content)?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

/// Extracts the first `Path("...")` value from a RON config or state snippet,
/// unescaping RON string escapes (`\"` and `\\`).
pub fn extract_ron_path(content: &str) -> Option<PathBuf> {
    let start = content.find("Path(\"")?;
    let rest = &content[start + 6..];
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                } else {
                    return None;
                }
            }
            '"' => {
                return Some(PathBuf::from(out));
            }
            other => out.push(other),
        }
    }
    None
}

/// Returns whether COSMIC is currently using Dark mode (`true`) or Light mode (`false`),
/// matching `cosmic-bg`'s `Mode::current()` default of `Dark`.
pub fn cosmic_is_dark_mode() -> bool {
    let Some(config_dir) = dirs::config_dir() else {
        return true;
    };
    let mode_path = config_dir
        .join("cosmic")
        .join("com.system76.CosmicTheme.Mode")
        .join("v1")
        .join("is_dark");
    match fs::read_to_string(mode_path) {
        Ok(content) => content.trim() != "false",
        Err(_) => true,
    }
}

/// Detects whether the installed COSMIC desktop uses per-mode background configs
/// (`com.system76.CosmicBackground.Dark` / `.Light`, introduced in COSMIC 1.12 / `cosmic-bg` 1.12).
fn cosmic_uses_per_mode_backgrounds() -> bool {
    if Path::new("/usr/share/cosmic/com.system76.CosmicBackground.Dark").exists()
        || Path::new("/usr/share/cosmic/com.system76.CosmicBackground.Light").exists()
    {
        return true;
    }
    if let Some(config_dir) = dirs::config_dir() {
        let cosmic_dir = config_dir.join("cosmic");
        if cosmic_dir
            .join("com.system76.CosmicBackground.Dark")
            .exists()
            || cosmic_dir
                .join("com.system76.CosmicBackground.Light")
                .exists()
        {
            return true;
        }
    }
    false
}

fn cosmic_background_mode_dir(is_dark: bool) -> Option<PathBuf> {
    let config_dir = dirs::config_dir()?;
    let ns = if is_dark {
        "com.system76.CosmicBackground.Dark"
    } else {
        "com.system76.CosmicBackground.Light"
    };
    Some(config_dir.join("cosmic").join(ns).join("v1"))
}

fn cosmic_background_legacy_dir() -> Option<PathBuf> {
    Some(
        dirs::config_dir()?
            .join("cosmic")
            .join("com.system76.CosmicBackground")
            .join("v1"),
    )
}

/// Returns the `v1` directory that `cosmic-bg` is actively watching for the current theme mode.
pub fn active_cosmic_background_dir() -> Option<PathBuf> {
    if cosmic_uses_per_mode_backgrounds() {
        cosmic_background_mode_dir(cosmic_is_dark_mode())
    } else {
        cosmic_background_legacy_dir()
    }
}

/// Returns all COSMIC background `v1` config directories that should stay synchronized
/// (both Dark and Light modes on COSMIC 1.12+, plus legacy `CosmicBackground` if present).
fn cosmic_background_sync_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    if cosmic_uses_per_mode_backgrounds() {
        if let Some(dark) = cosmic_background_mode_dir(true) {
            dirs_out.push(dark);
        }
        if let Some(light) = cosmic_background_mode_dir(false) {
            dirs_out.push(light);
        }
        if let Some(legacy) = cosmic_background_legacy_dir() {
            if legacy.exists() {
                dirs_out.push(legacy);
            }
        }
    } else if let Some(legacy) = cosmic_background_legacy_dir() {
        if legacy.exists() {
            dirs_out.push(legacy);
        }
    }
    dirs_out
}

fn read_cosmic_wallpaper_from_dir(dir: &Path) -> Option<PathBuf> {
    let same_on_all = fs::read_to_string(dir.join("same-on-all"))
        .map(|s| s.trim() != "false")
        .unwrap_or(true);

    if !same_on_all {
        if let Ok(bgs) = fs::read_to_string(dir.join("backgrounds")) {
            for line in bgs.lines() {
                let trimmed = line
                    .trim()
                    .trim_matches(|c| c == '[' || c == ']' || c == ',')
                    .trim();
                if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() > 2 {
                    let output_name = &trimmed[1..trimmed.len() - 1];
                    let out_path = dir.join(format!("output.{output_name}"));
                    if let Ok(content) = fs::read_to_string(out_path) {
                        if let Some(p) = extract_ron_path(&content) {
                            if is_supported_image(&p) {
                                return Some(p);
                            }
                        }
                    }
                }
            }
        }
    }

    let content = fs::read_to_string(dir.join("all")).ok()?;
    let p = extract_ron_path(&content)?;
    if is_supported_image(&p) {
        Some(p)
    } else {
        None
    }
}

pub fn current_cosmic_wallpaper() -> Option<PathBuf> {
    // 1. Check the actively watched COSMIC background config directory (Dark/Light on 1.12+, or legacy)
    if let Some(active_dir) = active_cosmic_background_dir() {
        if let Some(p) = read_cosmic_wallpaper_from_dir(&active_dir) {
            return Some(p);
        }
    }

    // 2. Check cosmic-bg's runtime state file (handles directory slideshows & system defaults)
    if let Some(state_path) = cosmic_bg_state_wallpapers_path() {
        if let Ok(content) = fs::read_to_string(state_path) {
            if let Some(p) = extract_ron_path(&content) {
                if is_supported_image(&p) {
                    return Some(p);
                }
            }
        }
    }

    // 3. Fallback to legacy CosmicBackground/v1/all
    if let Some(legacy_dir) = cosmic_background_legacy_dir() {
        if let Some(p) = read_cosmic_wallpaper_from_dir(&legacy_dir) {
            return Some(p);
        }
    }

    None
}

pub fn discover_cosmic_wallpapers() -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Some(config_dir) = dirs::config_dir() else {
        return found;
    };

    // 1. Check com.system76.CosmicSettings.Wallpaper/v1/custom-images
    let custom_images_path = config_dir
        .join("cosmic")
        .join("com.system76.CosmicSettings.Wallpaper")
        .join("v1")
        .join("custom-images");

    if let Ok(content) = fs::read_to_string(&custom_images_path) {
        for line in content.lines() {
            let trimmed = line.trim().trim_matches(',').trim();
            if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() > 2 {
                let p = PathBuf::from(&trimmed[1..trimmed.len() - 1]);
                if is_supported_image(&p) && !found.contains(&p) {
                    found.push(p);
                }
            }
        }
    }

    // 2. Check active, Dark, Light, and legacy COSMIC background configs
    let runtime_dir = DaemonState::runtime_dir();
    let cache_rendered_dir = rendered_wallpaper_dir();
    let mut candidates = Vec::new();
    if let Some(p) = current_cosmic_wallpaper() {
        candidates.push(p);
    }
    for dir in cosmic_background_sync_dirs() {
        if let Some(p) = read_cosmic_wallpaper_from_dir(&dir) {
            candidates.push(p);
        }
    }
    for p in candidates {
        if !p.starts_with(&runtime_dir) && !p.starts_with(&cache_rendered_dir) && !found.contains(&p)
        {
            found.push(p);
        }
    }

    found
}

/// Formats a RON `Entry` compatible with `cosmic-bg` (including COSMIC 1.12+).
/// Sets `transition_duration: 0` and `rotation_frequency: 0` so `cosmic-bg` commits our
/// chosen wallpaper immediately onto `Layer::Background` without running its own fade or
/// slideshow rotation underneath our daemon.
pub fn format_cosmic_background_entry(image_path: &Path, scaling_mode: ScalingMode) -> String {
    let resolved = fs::canonicalize(image_path).unwrap_or_else(|_| image_path.to_path_buf());
    let cosmic_scaling = match scaling_mode {
        ScalingMode::Zoom => "Zoom",
        // Matches WaylandRenderer's letterbox background rgb(14, 16, 22)
        ScalingMode::Fit => "Fit((0.055, 0.063, 0.086))",
        ScalingMode::Stretch => "Stretch",
    };

    let escaped_path = resolved
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!(
        "(\n    output: \"all\",\n    source: Path(\"{}\"),\n    filter_by_theme: false,\n    rotation_frequency: 0,\n    transition_duration: 0,\n    filter_method: Lanczos,\n    scaling_mode: {},\n    sampling_method: Alphanumeric,\n)\n",
        escaped_path, cosmic_scaling
    )
}

/// Checks whether a COSMIC background `v1` directory already matches our desired entry
/// and has `same-on-all` enabled.
fn cosmic_dir_matches_entry(dir: &Path, expected_all_ron: &str) -> bool {
    let same_on_all_ok = fs::read_to_string(dir.join("same-on-all"))
        .map(|s| s.trim() == "true")
        .unwrap_or(false);
    if !same_on_all_ok {
        return false;
    }
    fs::read_to_string(dir.join("all"))
        .map(|s| s.trim() == expected_all_ron.trim())
        .unwrap_or(false)
}

/// Updates COSMIC's background configuration files (Dark, Light, and legacy) atomically so
/// `cosmic-bg`, COSMIC Settings, and the lock screen always reflect our daemon's active wallpaper.
///
/// Returns `true` if the actively watched COSMIC config directory was modified.
pub fn sync_cosmic_background_file(image_path: &Path, scaling_mode: ScalingMode) -> bool {
    let ron_content = format_cosmic_background_entry(image_path, scaling_mode);
    let active_dir = active_cosmic_background_dir();
    let mut active_changed = false;

    for dir in cosmic_background_sync_dirs() {
        let is_active = active_dir.as_deref() == Some(dir.as_path());
        if fs::create_dir_all(&dir).is_err() {
            continue;
        }

        let same_on_all_path = dir.join("same-on-all");
        let needs_same_on_all = fs::read_to_string(&same_on_all_path)
            .map(|s| s.trim() != "true")
            .unwrap_or(true);
        if needs_same_on_all {
            if atomic_write_cosmic_file(&same_on_all_path, "true\n").is_ok() && is_active {
                active_changed = true;
            }
        }

        let all_bg_path = dir.join("all");
        let needs_all_write = fs::read_to_string(&all_bg_path)
            .map(|s| s.trim() != ron_content.trim())
            .unwrap_or(true);
        if needs_all_write {
            if atomic_write_cosmic_file(&all_bg_path, &ron_content).is_ok() && is_active {
                active_changed = true;
            }
        }
    }

    active_changed
}

/// Ensures COSMIC's active background configuration still matches our daemon's chosen wallpaper.
/// If COSMIC Settings, a Theme Constellation bundle, or another tool overwrote the config while
/// our daemon is active, immediately re-syncs our wallpaper back to COSMIC.
///
/// Returns `true` if a drift was detected and repaired.
pub fn ensure_cosmic_background_synced(image_path: &Path, scaling_mode: ScalingMode) -> bool {
    let Some(active_dir) = active_cosmic_background_dir() else {
        return false;
    };
    let expected = format_cosmic_background_entry(image_path, scaling_mode);
    if cosmic_dir_matches_entry(&active_dir, &expected) {
        return false;
    }
    sync_cosmic_background_file(image_path, scaling_mode)
}

/// Creates a 256-byte lookup table for brightness adjustments in the range [-100, 100].
/// - At -100%: all values are 0 (completely black).
/// - At 0%: identity mapping (original image).
/// - At +100%: all values smoothly reach 255 (completely white).
/// - Symmetric, continuous linear interpolation, matching phone gallery brightness adjustments.
pub fn create_brightness_lut(brightness: i32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let b = brightness.clamp(-100, 100) as f32 / 100.0;
    if b < 0.0 {
        let factor = 1.0 + b; // in [0.0, 1.0]
        for i in 0..256 {
            lut[i] = ((i as f32) * factor).round().clamp(0.0, 255.0) as u8;
        }
    } else {
        for i in 0..256 {
            lut[i] = ((i as f32) + (255.0 - (i as f32)) * b)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    lut
}

/// Persistent directory (`$XDG_CACHE_HOME/cachyos-wallpaper-slideshow`) for brightness-adjusted
/// wallpapers handed to `cosmic-bg`. Storing these in `~/.cache` instead of ephemeral
/// `$XDG_RUNTIME_DIR` ensures `cosmic-greeter-daemon` can still read the last active wallpaper
/// from `~/.local/state/cosmic/com.system76.CosmicBackground/v1/wallpapers` on the login screen
/// after a reboot.
pub fn rendered_wallpaper_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("cachyos-wallpaper-slideshow")
}

/// If `path` is a legacy ephemeral rendered wallpaper inside `$XDG_RUNTIME_DIR`, copies it
/// atomically into persistent [`rendered_wallpaper_dir`] so it survives reboots for the login
/// screen greeter.
pub fn persist_ephemeral_rendered_wallpaper(path: &Path) -> Option<PathBuf> {
    let legacy_dir = DaemonState::runtime_dir().join("cachyos-wallpaper-slideshow");
    if !path.starts_with(&legacy_dir) || !path.is_file() {
        return None;
    }
    let target_dir = rendered_wallpaper_dir();
    fs::create_dir_all(&target_dir).ok()?;
    let seq = RENDERED_WALLPAPER_SEQ.fetch_add(1, Ordering::Relaxed);
    let target_path = target_dir.join(format!(
        "rendered_wallpaper_{}_{}.png",
        std::process::id(),
        seq
    ));
    let tmp_path = target_dir.join(format!(
        ".rendered_wallpaper_{}_{}.png.tmp",
        std::process::id(),
        seq
    ));
    fs::copy(path, &tmp_path).ok()?;
    fs::rename(&tmp_path, &target_path).ok()?;
    Some(target_path)
}

/// Maximum file size (2 MB) for handing an unmodified `brightness == 0` wallpaper directly
/// to `cosmic-bg` / `cosmic-greeter-daemon`. Larger files (e.g. 10–35 MB smartphone JPEGs or
/// uncompressed PNGs) are cached as a fast display-sized q=92 JPEG (~0.8–1.2 MB) so D-Bus
/// transfer to `cosmic-greeter` and login decoding by `cosmic-bg` take ~15ms instead of seconds.
pub const DIRECT_COSMIC_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Writes an already-decoded, display-capped RGB8 image (optionally with brightness LUT applied)
/// into a unique persistent high-quality JPEG (`quality = 92`, typically ~0.8–1.2 MB) in
/// `$XDG_CACHE_HOME/cachyos-wallpaper-slideshow`.
///
/// Using compact display-sized JPEG instead of a 20+ MB PNG cuts `cosmic-greeter-daemon`'s
/// D-Bus transfer and `cosmic-bg`'s startup decode by ~20–25×, eliminating multi-second grey
/// screens on boot and login.
pub fn write_brightness_adjusted_rgb_for_cosmic(
    rgb: &[u8],
    width: u32,
    height: u32,
    brightness: i32,
) -> Result<PathBuf> {
    let out_dir = rendered_wallpaper_dir();
    fs::create_dir_all(&out_dir)?;
    let seq = RENDERED_WALLPAPER_SEQ.fetch_add(1, Ordering::Relaxed);
    let rendered_path = out_dir.join(format!(
        "rendered_wallpaper_{}_{}.jpg",
        std::process::id(),
        seq
    ));

    let adjusted_buf: Option<Vec<u8>> = if brightness == 0 {
        None
    } else {
        let lut = create_brightness_lut(brightness);
        let mut adjusted = vec![0u8; rgb.len()];
        adjusted
            .par_chunks_exact_mut(3)
            .zip(rgb.par_chunks_exact(3))
            .for_each(|(dst, src)| {
                dst[0] = lut[src[0] as usize];
                dst[1] = lut[src[1] as usize];
                dst[2] = lut[src[2] as usize];
            });
        Some(adjusted)
    };
    let pixels = adjusted_buf.as_deref().unwrap_or(rgb);

    let tmp_path = out_dir.join(format!(
        ".rendered_wallpaper_{}_{}.jpg.tmp",
        std::process::id(),
        seq
    ));
    {
        let file = fs::File::create(&tmp_path)?;
        let writer = BufWriter::with_capacity(256 * 1024, file);
        let encoder = JpegEncoder::new_with_quality(writer, 92);
        encoder.write_image(pixels, width, height, ColorType::Rgb8.into())?;
    }
    fs::rename(&tmp_path, &rendered_path)?;

    Ok(rendered_path)
}

/// Resolves the file path to give to `cosmic-bg`.
/// If brightness is 0% and the original file is already compact (`<= 2 MB` and `<= 3840x2160`),
/// returns the canonical original file path directly with zero extra files.
/// Otherwise, renders a fast display-sized q=92 JPEG in `$XDG_CACHE_HOME/cachyos-wallpaper-slideshow`
/// so `cosmic-bg` always sees a fresh path and `cosmic-greeter` loads instantaneously after reboot.
pub fn resolve_wallpaper_for_cosmic(original_path: &Path, brightness: i32) -> Result<PathBuf> {
    if brightness == 0 {
        let small_enough = fs::metadata(original_path)
            .map(|m| m.len() <= DIRECT_COSMIC_MAX_BYTES)
            .unwrap_or(false);
        let dims_ok = image::image_dimensions(original_path)
            .map(|(w, h)| w <= 3840 && h <= 2160)
            .unwrap_or(false);
        if small_enough && dims_ok {
            return Ok(
                fs::canonicalize(original_path).unwrap_or_else(|_| original_path.to_path_buf())
            );
        }
    }

    let img = image::open(original_path).with_context(|| {
        format!(
            "Failed to open image for brightness adjustment: {}",
            original_path.display()
        )
    })?;
    // Cap oversized photos (e.g. 50–200 MP JPEGs) to 4K-class dimensions so fallback renders
    // stay fast and tiny (~0.8–1.5 MB) for cosmic-greeter D-Bus transfer and cosmic-bg startup.
    let (src_w, src_h) = (img.width(), img.height());
    let cap_scale = (3840.0 / src_w.max(1) as f64).max(2160.0 / src_h.max(1) as f64);
    let img = if cap_scale < 0.99 {
        let nw = ((src_w as f64 * cap_scale).round() as u32).max(1);
        let nh = ((src_h as f64 * cap_scale).round() as u32).max(1);
        img.resize_exact(nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    write_brightness_adjusted_rgb_for_cosmic(rgb.as_raw(), w, h, brightness)
}

/// Removes stale rendered wallpapers (`.jpg` and legacy `.png`) in `dir` while keeping `keep_path`.
pub fn cleanup_rendered_wallpapers_in_dir(dir: &Path, keep_path: &Path) {
    let keep_canon = fs::canonicalize(keep_path).unwrap_or_else(|_| keep_path.to_path_buf());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("rendered_wallpaper")
            && (name.ends_with(".jpg") || name.ends_with(".png"))
        {
            let p_canon = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
            if p_canon != keep_canon {
                let _ = fs::remove_file(&p);
            }
        }
    }
}

/// Removes stale brightness-adjusted rendered PNGs in both the persistent cache directory and
/// the legacy `$XDG_RUNTIME_DIR` folder after `cosmic-bg` has committed `keep_path`.
pub fn cleanup_old_rendered_wallpapers(keep_path: &Path) {
    cleanup_rendered_wallpapers_in_dir(&rendered_wallpaper_dir(), keep_path);
    let legacy_runtime_dir = DaemonState::runtime_dir().join("cachyos-wallpaper-slideshow");
    cleanup_rendered_wallpapers_in_dir(&legacy_runtime_dir, keep_path);
}

/// Returns the path to `cosmic-bg`'s state file (`~/.local/state/cosmic/com.system76.CosmicBackground/v1/wallpapers`),
/// which `cosmic-bg` updates when it processes a new wallpaper.
pub fn cosmic_bg_state_wallpapers_path() -> Option<PathBuf> {
    let state_dir =
        dirs::state_dir().or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))?;
    let p = state_dir
        .join("cosmic")
        .join("com.system76.CosmicBackground")
        .join("v1")
        .join("wallpapers");
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// Waits until `cosmic-bg` has finished decoding, Lanczos-scaling, and committing `target_path`
/// to all outputs underneath our `Layer::Bottom` crossfade surface.
pub fn wait_for_cosmic_bg_commit(
    target_path: &Path,
    previous_mtime: Option<SystemTime>,
    config_changed: bool,
    timeout: Duration,
) {
    let Some(state_file) = cosmic_bg_state_wallpapers_path() else {
        if config_changed {
            std::thread::sleep(Duration::from_millis(650));
        }
        return;
    };

    let canonical_target =
        fs::canonicalize(target_path).unwrap_or_else(|_| target_path.to_path_buf());
    let target_str = canonical_target.to_string_lossy();

    // If COSMIC config was already identical and state already shows this exact target,
    // `cosmic-bg` won't rewrite the state file — return immediately.
    if !config_changed {
        if let Ok(content) = fs::read_to_string(&state_file) {
            if content.contains(target_str.as_ref()) {
                return;
            }
        }
    }

    let start = Instant::now();
    let settle_delay = Duration::from_millis(220);

    while start.elapsed() < timeout {
        let curr_mtime = fs::metadata(&state_file).and_then(|m| m.modified()).ok();
        let mtime_changed = match (previous_mtime, curr_mtime) {
            (Some(prev), Some(curr)) => curr > prev,
            _ => true,
        };

        if mtime_changed {
            if let Ok(content) = fs::read_to_string(&state_file) {
                if content.contains(target_str.as_ref()) {
                    // Ensure at least 220ms have elapsed since cosmic-bg wrote its state file
                    // so its SHM buffer is 100% committed and latched on every output before
                    // our Layer::Bottom surface unmaps.
                    if let Some(modified) = curr_mtime {
                        if let Ok(since_mod) = modified.elapsed() {
                            if since_mod < settle_delay {
                                std::thread::sleep(settle_delay - since_mod);
                            }
                            return;
                        }
                    }
                    std::thread::sleep(settle_delay);
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    Next,
    Prev,
    SetWallpaper(PathBuf),
    Reload,
    TogglePause,
    Stop,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DaemonState {
    pub pid: u32,
    pub running: bool,
    pub paused: bool,
    #[serde(default)]
    pub battery_paused: bool,
    pub current_wallpaper: Option<PathBuf>,
    pub next_wallpaper: Option<PathBuf>,
    pub cycle_started_unix_ms: u64,
    pub cycle_duration_ms: u64,
    pub active_rotation_count: usize,
    #[serde(default)]
    pub active_period: Option<TimePeriod>,
    pub transitioning: bool,
    /// When rapid manual skips (`Next`/`Prev`/`SetWallpaper`) are coalesced or arrive mid-fade,
    /// holds the final landing wallpaper immediately so the GUI can preview where we will land.
    #[serde(default)]
    pub queued_target: Option<PathBuf>,
    /// Number of coalesced manual skips currently pending (shown as `+N` badge in the GUI).
    #[serde(default)]
    pub queued_skips: u32,
    pub backend_info: String,
    pub updated_unix_ms: u64,
}

impl DaemonState {
    pub fn runtime_dir() -> PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
    }

    pub fn state_path() -> PathBuf {
        Self::runtime_dir().join("cachyos-wallpaper-slideshow-state.json")
    }

    pub fn socket_path() -> PathBuf {
        Self::runtime_dir().join("cachyos-wallpaper-slideshow.sock")
    }

    pub fn load() -> Option<Self> {
        let data = fs::read_to_string(Self::state_path()).ok()?;
        let state: Self = serde_json::from_str(&data).ok()?;
        // Verify process is alive
        if state.pid > 0 && Path::new(&format!("/proc/{}", state.pid)).exists() {
            Some(state)
        } else {
            None
        }
    }

    pub fn save(&mut self) {
        self.updated_unix_ms = now_unix_ms();
        let path = Self::state_path();
        let tmp = path.with_extension("json.tmp");
        if let Ok(data) = serde_json::to_string(&self) {
            if fs::write(&tmp, data).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
    }

    pub fn remaining_secs(&self) -> f64 {
        if self.paused || self.battery_paused || self.cycle_duration_ms == 0 {
            return 0.0;
        }
        let now = now_unix_ms();
        let end = self
            .cycle_started_unix_ms
            .saturating_add(self.cycle_duration_ms);
        if now >= end {
            0.0
        } else {
            (end - now) as f64 / 1000.0
        }
    }

    pub fn progress_fraction(&self) -> f32 {
        if self.cycle_duration_ms == 0 {
            return 0.0;
        }
        let now = now_unix_ms();
        let elapsed = now.saturating_sub(self.cycle_started_unix_ms);
        (elapsed as f32 / self.cycle_duration_ms as f32).clamp(0.0, 1.0)
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn format_duration_human(secs: f64) -> String {
    let total_secs = secs.round().max(0.0) as u64;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    if hours > 0 {
        format!("{}h {:02}m {:02}s", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("{}m {:02}s", minutes, seconds)
    } else {
        format!("{}s", seconds)
    }
}

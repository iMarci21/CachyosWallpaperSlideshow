mod config;
mod daemon;
mod gui;
mod wayland;

use anyhow::Result;
use clap::{Parser, Subcommand};
use config::{format_duration_human, DaemonState, IpcCommand};

#[derive(Parser)]
#[command(
    name = "cachyos-wallpaper-slideshow",
    version,
    about = "Smooth 60 FPS Wayland wallpaper slideshow & rotation manager for CachyOS / COSMIC"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the graphical wallpaper rotation manager (default)
    Gui,
    /// Run the background Wayland crossfade slideshow daemon
    Daemon,
    /// Immediately crossfade to the next wallpaper in the rotation
    Next,
    /// Immediately crossfade to the previous wallpaper
    Prev,
    /// Pause or resume the wallpaper rotation timer
    TogglePause,
    /// Reload configuration in the running daemon
    Reload,
    /// Stop the running background daemon
    Stop,
    /// Show the current status of the wallpaper slideshow daemon
    Status,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command.unwrap_or(Commands::Gui) {
        Commands::Gui => gui::run_gui(),
        Commands::Daemon => daemon::run_daemon(),
        Commands::Next => {
            if !daemon::is_daemon_running() {
                daemon::spawn_daemon_background()?;
            } else {
                daemon::send_ipc_command(&IpcCommand::Next)?;
            }
            Ok(())
        }
        Commands::Prev => {
            daemon::send_ipc_command(&IpcCommand::Prev)?;
            Ok(())
        }
        Commands::TogglePause => {
            daemon::send_ipc_command(&IpcCommand::TogglePause)?;
            Ok(())
        }
        Commands::Reload => {
            daemon::send_ipc_command(&IpcCommand::Reload)?;
            Ok(())
        }
        Commands::Stop => {
            daemon::stop_daemon()?;
            println!("Stopped cachyos-wallpaper-slideshow daemon.");
            Ok(())
        }
        Commands::Status => {
            if let Some(state) = DaemonState::load() {
                println!("Status: Running (PID {})", state.pid);
                println!("Backend: {}", state.backend_info);
                if let Some(period) = state.active_period {
                    println!("Active Period: {} {}", period.icon(), period.as_str());
                }
                println!("Paused: {}", state.paused);
                if state.battery_paused {
                    println!("Paused on Battery: true");
                }
                println!(
                    "Active Rotation Pool: {} wallpapers",
                    state.active_rotation_count
                );
                if let Some(curr) = &state.current_wallpaper {
                    println!("Current Wallpaper: {}", curr.display());
                }
                if let Some(queued) = &state.queued_target {
                    println!(
                        "Queued Target: {} (+{} skip{})",
                        queued.display(),
                        state.queued_skips,
                        if state.queued_skips == 1 { "" } else { "s" }
                    );
                }
                if let Some(next) = &state.next_wallpaper {
                    println!("Next Wallpaper: {}", next.display());
                }
                if !state.paused && !state.battery_paused {
                    println!(
                        "Next Switch In: {} (cycle target: {})",
                        format_duration_human(state.remaining_secs()),
                        format_duration_human(state.cycle_duration_ms as f64 / 1000.0)
                    );
                }
            } else {
                println!("Status: Stopped");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{
        cleanup_rendered_wallpapers_in_dir, create_brightness_lut, extract_ron_path,
        format_cosmic_background_entry, format_time_hhmm, is_on_battery_in_dir,
        rendered_wallpaper_dir, DaemonState, FadeStyle, OrderMode, ScalingMode, SlideshowConfig,
        TimePeriod, TimeUnit, WallpaperSchedule,
    };
    use crate::wayland::{
        alpha_multiplier, blend_center_expand_xrgb8888, blend_soft_wipe_xrgb8888, blend_xrgb8888,
        smootherstep,
        DecodedWallpaper,
    };
    use image::{DynamicImage, Rgb, RgbImage};
    use std::path::{Path, PathBuf};

    #[test]
    fn test_interval_and_randomization_bounds() {
        let mut cfg = SlideshowConfig {
            wallpapers: Vec::new(),
            interval_value: 5.0,
            interval_unit: TimeUnit::Minutes,
            randomize_interval: true,
            jitter_value: 1.5,
            order_mode: OrderMode::Shuffle,
            fade_style: FadeStyle::Crossfade,
            fade_duration_secs: 1.5,
            scaling_mode: crate::config::ScalingMode::Zoom,
            paused: false,
            pause_on_battery: false,
            sync_cosmic_config: false,
            day_start_minutes: 7 * 60,
            night_start_minutes: 20 * 60,
        };

        let (min_s, max_s) = cfg.interval_bounds_secs();
        assert!((min_s - 210.0).abs() < 1e-6); // 3.5 minutes = 210s
        assert!((max_s - 390.0).abs() < 1e-6); // 6.5 minutes = 390s

        for _ in 0..50 {
            let sampled = cfg.sample_next_duration().as_secs_f64();
            assert!(sampled >= 210.0 && sampled <= 390.0);
        }

        cfg.randomize_interval = false;
        let (min_fixed, max_fixed) = cfg.interval_bounds_secs();
        assert!((min_fixed - 300.0).abs() < 1e-6);
        assert!((max_fixed - 300.0).abs() < 1e-6);
    }

    #[test]
    fn test_smoothstep_crossfade_blending() {
        let from = vec![0u8, 100u8, 200u8, 255u8];
        let to = vec![200u8, 100u8, 0u8, 255u8];
        let mut dst = vec![0u8; 4];

        blend_xrgb8888(&from, &to, &mut dst, 0.0);
        assert_eq!(dst, from);

        blend_xrgb8888(&from, &to, &mut dst, 1.0);
        assert_eq!(dst, to);

        blend_xrgb8888(&from, &to, &mut dst, 0.5);
        assert_eq!(dst, vec![100u8, 100u8, 100u8, 255u8]);
    }

    #[test]
    fn test_random_fade_style_resolution() {
        assert_eq!(
            FadeStyle::Crossfade.resolve_for_transition(),
            FadeStyle::Crossfade
        );
        assert_eq!(
            FadeStyle::CenterExpand.resolve_for_transition(),
            FadeStyle::CenterExpand
        );
        assert_eq!(
            FadeStyle::SoftWipe.resolve_for_transition(),
            FadeStyle::SoftWipe
        );

        let mut saw_crossfade = false;
        let mut saw_center_expand = false;
        let mut saw_soft_wipe = false;
        for _ in 0..300 {
            let resolved = FadeStyle::Random.resolve_for_transition();
            assert_ne!(resolved, FadeStyle::Random);
            match resolved {
                FadeStyle::Crossfade => saw_crossfade = true,
                FadeStyle::CenterExpand => saw_center_expand = true,
                FadeStyle::SoftWipe => saw_soft_wipe = true,
                FadeStyle::Random => unreachable!(),
            }
        }
        assert!(saw_crossfade && saw_center_expand && saw_soft_wipe);
    }

    #[test]
    fn test_soft_wipe_blending() {
        let w = 200u32;
        let h = 40u32;
        let pixels = (w * h) as usize;
        let mut from = vec![0u8; pixels * 4];
        let mut to = vec![0u8; pixels * 4];
        for px in from.chunks_exact_mut(4) {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 255;
        }
        for px in to.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 120;
            px[2] = 60;
            px[3] = 255;
        }
        let mut dst = vec![0u8; pixels * 4];

        blend_soft_wipe_xrgb8888(&from, &to, &mut dst, w, h, 0.0);
        assert_eq!(dst, from);

        blend_soft_wipe_xrgb8888(&from, &to, &mut dst, w, h, 1.0);
        assert_eq!(dst, to);

        // Midpoint: left edge is fully revealed, right edge is still old image, monotonic L -> R
        blend_soft_wipe_xrgb8888(&from, &to, &mut dst, w, h, 0.5);
        let idx = |x: u32, y: u32| ((y * w + x) as usize) * 4;
        assert_eq!(dst[idx(0, 0)], 200);
        assert_eq!(dst[idx(w - 1, 0)], 0);
        // Same column across rows must match
        assert_eq!(dst[idx(100, 0)], dst[idx(100, h - 1)]);
        // Monotonic non-increasing from left to right
        for x in 1..w {
            assert!(dst[idx(x - 1, 0)] >= dst[idx(x, 0)]);
        }
    }

    #[test]
    fn test_center_expand_radial_blending() {
        let w = 200u32;
        let h = 100u32;
        let pixels = (w * h) as usize;
        let mut from = vec![0u8; pixels * 4];
        let mut to = vec![0u8; pixels * 4];
        for px in from.chunks_exact_mut(4) {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 255;
        }
        for px in to.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 100;
            px[2] = 50;
            px[3] = 255;
        }
        let mut dst = vec![0u8; pixels * 4];

        // progress = 0.0 -> 100% from
        blend_center_expand_xrgb8888(&from, &to, &mut dst, w, h, 0.0);
        assert_eq!(dst, from);

        // progress = 1.0 -> 100% to (including all 4 corners)
        blend_center_expand_xrgb8888(&from, &to, &mut dst, w, h, 1.0);
        assert_eq!(dst, to);

        // Intermediate progress = 0.35: center is strongly revealed while corners are still untouched
        blend_center_expand_xrgb8888(&from, &to, &mut dst, w, h, 0.35);
        let idx = |x: u32, y: u32| ((y * w + x) as usize) * 4;
        let center_b = dst[idx(w / 2, h / 2)];
        let mid_b = dst[idx(w / 2 + 25, h / 2)];
        let corner_b = dst[idx(0, 0)];
        assert!(center_b > 150, "center should fade in first (got {center_b})");
        assert!(center_b >= mid_b, "radial fade must be monotonic from center outward");
        assert!(mid_b >= corner_b, "mid-radius must lead corner");
        assert_eq!(corner_b, 0, "corner must still be old image at progress 0.35");

        // Late progress = 0.85: center is 100% new image, corners are partially faded in
        blend_center_expand_xrgb8888(&from, &to, &mut dst, w, h, 0.85);
        assert_eq!(dst[idx(w / 2, h / 2)], 200);
        assert!(dst[idx(0, 0)] > 0 && dst[idx(0, 0)] < 200);
    }

    #[test]
    fn test_smootherstep_and_alpha_multiplier() {
        assert_eq!(smootherstep(-0.5), 0.0);
        assert_eq!(smootherstep(0.0), 0.0);
        assert!((smootherstep(0.5) - 0.5).abs() < 1e-6);
        assert_eq!(smootherstep(1.0), 1.0);
        assert_eq!(smootherstep(1.5), 1.0);

        // Strictly monotonic on [0, 1]
        let mut prev = 0.0f32;
        for i in 1..=100 {
            let cur = smootherstep(i as f32 / 100.0);
            assert!(cur >= prev);
            prev = cur;
        }

        assert_eq!(alpha_multiplier(0.0), 0);
        assert_eq!(alpha_multiplier(1.0), u32::MAX);
        let half = alpha_multiplier(0.5);
        assert!((half as i64 - (u32::MAX as i64 / 2)).abs() <= 2);
    }

    #[test]
    fn test_decoded_wallpaper_downscale_and_xrgb_scaling() {
        // 1. Oversized 800x400 image capped for 200x100 display -> exact 4x box-area downscale to 200x100
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(800, 400, Rgb([40, 120, 200])));
        let decoded = DecodedWallpaper::from_dynamic_image(img, 200, 100);
        assert_eq!((decoded.width, decoded.height), (200, 100));

        // 1:1 fast path for Zoom on matching dimensions -> XRGB8888 [B, G, R, 255]
        let xrgb_1to1 = decoded.scale_to_xrgb8888(200, 100, ScalingMode::Zoom, 0);
        assert_eq!(xrgb_1to1.len(), 200 * 100 * 4);
        assert_eq!(&xrgb_1to1[0..4], &[200, 120, 40, 255]);

        // Brightness -100% turns image black while preserving X channel = 255
        let xrgb_black = decoded.scale_to_xrgb8888(200, 100, ScalingMode::Stretch, -100);
        assert_eq!(&xrgb_black[0..4], &[0, 0, 0, 255]);

        // Fit mode of 200x100 (2:1) into 200x200 (1:1) -> top/bottom letterbox [22, 16, 14, 255]
        let xrgb_fit = decoded.scale_to_xrgb8888(200, 200, ScalingMode::Fit, 0);
        assert_eq!(xrgb_fit.len(), 200 * 200 * 4);
        assert_eq!(&xrgb_fit[0..4], &[22, 16, 14, 255]); // top letterbox bar
        let mid_idx = (100 * 200 + 100) * 4;
        assert_eq!(&xrgb_fit[mid_idx..mid_idx + 4], &[200, 120, 40, 255]); // centered image

        // >2x box-area downscale path inside scale_to_xrgb8888 (200x100 -> 50x25)
        let xrgb_down = decoded.scale_to_xrgb8888(50, 25, ScalingMode::Zoom, 0);
        assert_eq!(xrgb_down.len(), 50 * 25 * 4);
        assert_eq!(&xrgb_down[0..4], &[200, 120, 40, 255]);

        // Bilinear path inside scale_to_xrgb8888 (200x100 -> 150x75)
        let xrgb_bilin = decoded.scale_to_xrgb8888(150, 75, ScalingMode::Stretch, 0);
        assert_eq!(xrgb_bilin.len(), 150 * 75 * 4);
        assert_eq!(&xrgb_bilin[0..4], &[200, 120, 40, 255]);
    }

    #[test]
    fn test_brightness_lut() {
        // 0% brightness must be identity
        let lut_identity = create_brightness_lut(0);
        for i in 0..256 {
            assert_eq!(lut_identity[i], i as u8);
        }

        // -100% brightness must be completely black
        let lut_black = create_brightness_lut(-100);
        for &val in &lut_black {
            assert_eq!(val, 0);
        }

        // +100% brightness must be completely white
        let lut_white = create_brightness_lut(100);
        for &val in &lut_white {
            assert_eq!(val, 255);
        }

        // Clamping check
        assert_eq!(create_brightness_lut(-150), lut_black);
        assert_eq!(create_brightness_lut(150), lut_white);

        // Monotonicity check for intermediate values
        for &b in &[-75, -50, -25, 25, 50, 75] {
            let lut = create_brightness_lut(b);
            for i in 1..256 {
                assert!(
                    lut[i] >= lut[i - 1],
                    "LUT must be monotonic at brightness {}",
                    b
                );
            }
        }
    }

    #[test]
    fn test_day_night_schedule_boundaries_and_matching() {
        let mut cfg = SlideshowConfig {
            wallpapers: Vec::new(),
            day_start_minutes: 7 * 60,    // 07:00
            night_start_minutes: 20 * 60, // 20:00
            ..SlideshowConfig::default()
        };

        assert_eq!(format_time_hhmm(7 * 60), "07:00");
        assert_eq!(format_time_hhmm(20 * 60 + 5), "20:05");

        // Normal schedule (07:00..20:00 is Day)
        assert_eq!(cfg.period_for_minutes(0), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(6 * 60 + 59), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(7 * 60), TimePeriod::Day);
        assert_eq!(cfg.period_for_minutes(12 * 60), TimePeriod::Day);
        assert_eq!(cfg.period_for_minutes(19 * 60 + 59), TimePeriod::Day);
        assert_eq!(cfg.period_for_minutes(20 * 60), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(23 * 60 + 59), TimePeriod::Night);

        // Wrapped schedule (e.g., Day starts at 21:00, Night starts at 06:00)
        cfg.day_start_minutes = 21 * 60;
        cfg.night_start_minutes = 6 * 60;
        assert_eq!(cfg.period_for_minutes(22 * 60), TimePeriod::Day);
        assert_eq!(cfg.period_for_minutes(2 * 60), TimePeriod::Day);
        assert_eq!(cfg.period_for_minutes(6 * 60), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(15 * 60), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(20 * 60 + 59), TimePeriod::Night);
        assert_eq!(cfg.period_for_minutes(21 * 60), TimePeriod::Day);

        // WallpaperSchedule matching
        assert!(WallpaperSchedule::Always.matches_period(TimePeriod::Day));
        assert!(WallpaperSchedule::Always.matches_period(TimePeriod::Night));
        assert!(WallpaperSchedule::Day.matches_period(TimePeriod::Day));
        assert!(!WallpaperSchedule::Day.matches_period(TimePeriod::Night));
        assert!(!WallpaperSchedule::Night.matches_period(TimePeriod::Day));
        assert!(WallpaperSchedule::Night.matches_period(TimePeriod::Night));

        // Backward-compatible config deserialization (missing schedule fields default cleanly)
        let legacy_json = r#"{
            "wallpapers": [{"path": "/tmp/a.png", "enabled": true, "brightness": -20}],
            "interval_value": 10.0,
            "interval_unit": "Minutes",
            "randomize_interval": false,
            "jitter_value": 0.0,
            "order_mode": "Shuffle",
            "fade_duration_secs": 2.5,
            "scaling_mode": "Zoom",
            "paused": false,
            "sync_cosmic_config": true
        }"#;
        let parsed: SlideshowConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.day_start_minutes, 7 * 60);
        assert_eq!(parsed.night_start_minutes, 20 * 60);
        assert_eq!(parsed.wallpapers[0].schedule, WallpaperSchedule::Always);
        assert_eq!(parsed.wallpapers[0].brightness, -20);
        assert_eq!(parsed.fade_style, FadeStyle::Crossfade);
        assert!(!parsed.pause_on_battery);
    }

    #[test]
    fn test_battery_detection_sysfs() {
        let base = std::env::temp_dir().join(format!(
            "cws_battery_test_{}_{}",
            std::process::id(),
            crate::config::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        // Empty (desktop) -> not on battery
        assert!(!is_on_battery_in_dir(&base));

        // Discharging peripheral (e.g. wireless mouse with scope=Device) -> ignored
        let mouse = base.join("hidpp_battery_0");
        std::fs::create_dir_all(&mouse).unwrap();
        std::fs::write(mouse.join("type"), "Battery\n").unwrap();
        std::fs::write(mouse.join("scope"), "Device\n").unwrap();
        std::fs::write(mouse.join("status"), "Discharging\n").unwrap();
        assert!(!is_on_battery_in_dir(&base));

        // Charging laptop battery -> not on battery
        let bat = base.join("BAT1");
        std::fs::create_dir_all(&bat).unwrap();
        std::fs::write(bat.join("type"), "Battery\n").unwrap();
        std::fs::write(bat.join("status"), "Charging\n").unwrap();
        assert!(!is_on_battery_in_dir(&base));

        // Discharging laptop battery -> on battery!
        std::fs::write(bat.join("status"), "Discharging\n").unwrap();
        assert!(is_on_battery_in_dir(&base));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_cosmic_1_12_ron_format_and_path_extraction() {
        let p = Path::new("/tmp/my \"quoted\" \\ wall.png");
        let ron_zoom = format_cosmic_background_entry(p, ScalingMode::Zoom);
        assert!(ron_zoom.contains("transition_duration: 0,"));
        assert!(ron_zoom.contains("rotation_frequency: 0,"));
        assert!(ron_zoom.contains("filter_by_theme: false,"));
        assert!(ron_zoom.contains("scaling_mode: Zoom,"));
        assert_eq!(extract_ron_path(&ron_zoom), Some(PathBuf::from(p)));

        let ron_fit = format_cosmic_background_entry(Path::new("/tmp/a.jpg"), ScalingMode::Fit);
        assert!(ron_fit.contains("scaling_mode: Fit((0.055, 0.063, 0.086)),"));
        assert_eq!(
            extract_ron_path(&ron_fit),
            Some(PathBuf::from("/tmp/a.jpg"))
        );

        let state_ron = "[\n    (\"eDP-1\", Path(\"/home/user/wp.png\")),\n]";
        assert_eq!(
            extract_ron_path(state_ron),
            Some(PathBuf::from("/home/user/wp.png"))
        );
    }

    #[test]
    fn test_persistent_rendered_wallpaper_dir_and_cleanup() {
        // Rendered wallpapers must live in persistent cache (not ephemeral $XDG_RUNTIME_DIR)
        // so cosmic-greeter-daemon can still read them on the login screen after reboot.
        let rdir = rendered_wallpaper_dir();
        let runtime_dir = DaemonState::runtime_dir();
        if dirs::cache_dir().is_some() {
            assert!(
                !rdir.starts_with(&runtime_dir),
                "rendered_wallpaper_dir ({}) must not be inside ephemeral runtime_dir ({})",
                rdir.display(),
                runtime_dir.display()
            );
        }

        let tmp = std::env::temp_dir().join(format!(
            "cws_cleanup_test_{}_{}",
            std::process::id(),
            crate::config::now_unix_ms()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let keep = tmp.join("rendered_wallpaper_1_2.jpg");
        let stale_png = tmp.join("rendered_wallpaper_1_1.png");
        let stale_jpg = tmp.join("rendered_wallpaper_1_0.jpg");
        let unrelated = tmp.join("other_file.png");
        std::fs::write(&keep, b"new").unwrap();
        std::fs::write(&stale_png, b"old_png").unwrap();
        std::fs::write(&stale_jpg, b"old_jpg").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        cleanup_rendered_wallpapers_in_dir(&tmp, &keep);
        assert!(keep.exists());
        assert!(!stale_png.exists());
        assert!(!stale_jpg.exists());
        assert!(unrelated.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_daemon_state_queued_fields_backward_compat() {
        let legacy = r#"{
            "pid": 123,
            "running": true,
            "paused": false,
            "current_wallpaper": "/tmp/a.jpg",
            "next_wallpaper": "/tmp/b.jpg",
            "cycle_started_unix_ms": 0,
            "cycle_duration_ms": 10000,
            "active_rotation_count": 2,
            "transitioning": false,
            "backend_info": "test",
            "updated_unix_ms": 0
        }"#;
        let parsed: DaemonState = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.queued_target, None);
        assert_eq!(parsed.queued_skips, 0);
        assert!(!parsed.battery_paused);
    }
}

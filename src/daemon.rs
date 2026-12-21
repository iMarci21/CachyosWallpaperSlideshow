use crate::config::{
    cleanup_old_rendered_wallpapers, current_cosmic_wallpaper, ensure_cosmic_background_synced,
    is_on_battery, now_unix_ms, persist_ephemeral_rendered_wallpaper, resolve_wallpaper_for_cosmic,
    sync_cosmic_background_file, DaemonState, IpcCommand, OrderMode, SlideshowConfig, TimePeriod,
};
use crate::wayland::{DecodedWallpaper, WaylandRenderer};
use anyhow::{Context, Result};
use rand::seq::SliceRandom;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct PreloadShared {
    /// Small MRU cache (newest at the back, capped at 3 entries ~40–60 MB total).
    cache: Vec<(PathBuf, (u32, u32), DecodedWallpaper)>,
    in_flight: Option<(PathBuf, (u32, u32))>,
    queued: Option<(PathBuf, (u32, u32))>,
    shutdown: bool,
}

/// Asynchronous background wallpaper pre-decoder & small MRU cache so `planned_next`
/// and recent wallpapers start crossfading in ~0 ms instead of blocking on disk decode.
struct WallpaperPreloader {
    shared: Arc<(Mutex<PreloadShared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl WallpaperPreloader {
    fn new() -> Self {
        let shared = Arc::new((
            Mutex::new(PreloadShared {
                cache: Vec::new(),
                in_flight: None,
                queued: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let shared_bg = Arc::clone(&shared);
        let worker = std::thread::spawn(move || {
            let (lock, cvar) = &*shared_bg;
            loop {
                let job = {
                    let mut guard = lock.lock().unwrap();
                    while guard.queued.is_none() && !guard.shutdown {
                        guard = cvar.wait(guard).unwrap();
                    }
                    if guard.shutdown {
                        break;
                    }
                    let Some((path, dims)) = guard.queued.take() else {
                        continue;
                    };
                    if guard.cache.iter().any(|(p, d, _)| p == &path && *d == dims) {
                        continue;
                    }
                    guard.in_flight = Some((path.clone(), dims));
                    (path, dims)
                };

                let decoded = DecodedWallpaper::load_for_max_dims(&job.0, job.1 .0, job.1 .1).ok();

                let mut guard = lock.lock().unwrap();
                guard.in_flight = None;
                if let Some(wp) = decoded {
                    Self::insert_cache_locked(&mut guard.cache, job.0, job.1, wp);
                }
                cvar.notify_all();
            }
        });

        Self {
            shared,
            worker: Some(worker),
        }
    }

    fn insert_cache_locked(
        cache: &mut Vec<(PathBuf, (u32, u32), DecodedWallpaper)>,
        path: PathBuf,
        dims: (u32, u32),
        wp: DecodedWallpaper,
    ) {
        if let Some(pos) = cache.iter().position(|(p, _, _)| p == &path) {
            cache.remove(pos);
        }
        cache.push((path, dims, wp));
        while cache.len() > 3 {
            cache.remove(0);
        }
    }

    fn prefetch(&self, path: Option<&Path>, dims: (u32, u32)) {
        let Some(path) = path else {
            return;
        };
        if !path.is_file() {
            return;
        }
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        if guard.cache.iter().any(|(p, d, _)| p == path && *d == dims) {
            return;
        }
        if guard
            .in_flight
            .as_ref()
            .map(|(p, d)| p == path && *d == dims)
            .unwrap_or(false)
        {
            return;
        }
        guard.queued = Some((path.to_path_buf(), dims));
        cvar.notify_all();
    }

    fn get_or_load(&self, path: &Path, dims: (u32, u32)) -> Result<DecodedWallpaper> {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap();
            // Wait if the background worker is already decoding this exact file
            while guard
                .in_flight
                .as_ref()
                .map(|(p, d)| p == path && *d == dims)
                .unwrap_or(false)
            {
                guard = cvar.wait(guard).unwrap();
            }
            if let Some(pos) = guard
                .cache
                .iter()
                .position(|(p, d, _)| p == path && *d == dims)
            {
                let entry = guard.cache.remove(pos);
                let wp = entry.2.clone();
                guard.cache.push(entry);
                return Ok(wp);
            }
        }

        let wp = DecodedWallpaper::load_for_max_dims(path, dims.0, dims.1)?;
        {
            let mut guard = lock.lock().unwrap();
            Self::insert_cache_locked(&mut guard.cache, path.to_path_buf(), dims, wp.clone());
        }
        Ok(wp)
    }
}

impl Drop for WallpaperPreloader {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap();
            guard.shutdown = true;
            guard.queued = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

struct RotationPlaylist {
    enabled: Vec<PathBuf>,
    order_mode: OrderMode,
    active_period: TimePeriod,
    seq_index: usize,
    shuffle_bag: Vec<PathBuf>,
    history: Vec<PathBuf>,
    current: Option<PathBuf>,
    planned_next: Option<PathBuf>,
}

impl RotationPlaylist {
    fn new(config: &SlideshowConfig, period: TimePeriod) -> Self {
        let mut p = Self {
            enabled: Vec::new(),
            order_mode: config.order_mode,
            active_period: period,
            seq_index: 0,
            shuffle_bag: Vec::new(),
            history: Vec::new(),
            current: None,
            planned_next: None,
        };
        p.rebuild(config, period);
        p
    }

    fn rebuild(&mut self, config: &SlideshowConfig, period: TimePeriod) {
        let new_enabled = config.enabled_wallpapers_for_period(period);
        let mode_changed = self.order_mode != config.order_mode;
        let period_changed = self.active_period != period;
        let list_changed = self.enabled != new_enabled;

        self.enabled = new_enabled;
        self.order_mode = config.order_mode;
        self.active_period = period;

        if self.enabled.is_empty() {
            self.shuffle_bag.clear();
            self.planned_next = None;
            return;
        }

        if list_changed || mode_changed || period_changed {
            self.shuffle_bag.clear();
            if let Some(curr) = &self.current {
                if let Some(pos) = self.enabled.iter().position(|p| p == curr) {
                    self.seq_index = (pos + 1) % self.enabled.len();
                } else {
                    self.seq_index %= self.enabled.len();
                }
            } else {
                self.seq_index = 0;
            }
            self.planned_next = None;
        }

        if self.planned_next.is_none()
            || !self
                .planned_next
                .as_ref()
                .map(|p| self.enabled.contains(p))
                .unwrap_or(false)
        {
            self.planned_next = self.draw_candidate();
        }
    }

    fn draw_candidate(&mut self) -> Option<PathBuf> {
        if self.enabled.is_empty() {
            return None;
        }
        if self.enabled.len() == 1 {
            return Some(self.enabled[0].clone());
        }

        match self.order_mode {
            OrderMode::Sequential => {
                let idx = self.seq_index % self.enabled.len();
                self.seq_index = (idx + 1) % self.enabled.len();
                let candidate = self.enabled[idx].clone();
                if Some(&candidate) == self.current.as_ref() && self.enabled.len() > 1 {
                    let next_idx = self.seq_index % self.enabled.len();
                    self.seq_index = (next_idx + 1) % self.enabled.len();
                    Some(self.enabled[next_idx].clone())
                } else {
                    Some(candidate)
                }
            }
            OrderMode::Shuffle => {
                // If the top of the existing bag equals `current` (e.g. after Prev/SetWallpaper),
                // swap with another item or refill so we never repeat the same wallpaper back-to-back.
                if self.shuffle_bag.last() == self.current.as_ref() {
                    if let Some(other_idx) = self
                        .shuffle_bag
                        .iter()
                        .position(|p| Some(p) != self.current.as_ref())
                    {
                        let last_idx = self.shuffle_bag.len() - 1;
                        self.shuffle_bag.swap(other_idx, last_idx);
                    } else {
                        self.shuffle_bag.clear();
                    }
                }
                if self.shuffle_bag.is_empty() {
                    let mut bag = self.enabled.clone();
                    let mut rng = rand::thread_rng();
                    bag.shuffle(&mut rng);
                    // Avoid immediate repeat across bag boundary when popping from end
                    if bag.len() > 1 && bag.last() == self.current.as_ref() {
                        let last_idx = bag.len() - 1;
                        bag.swap(0, last_idx);
                    }
                    self.shuffle_bag = bag;
                }
                self.shuffle_bag.pop()
            }
        }
    }

    fn advance_next(&mut self) -> Option<PathBuf> {
        if self.enabled.is_empty() {
            return None;
        }
        let next = self.planned_next.take().or_else(|| self.draw_candidate())?;
        if let Some(curr) = self.current.take() {
            if self.history.last() != Some(&curr) {
                self.history.push(curr);
                if self.history.len() > 64 {
                    self.history.remove(0);
                }
            }
        }
        self.current = Some(next.clone());
        self.planned_next = self.draw_candidate();
        Some(next)
    }

    fn advance_prev(&mut self) -> Option<PathBuf> {
        if let Some(prev) = self.history.pop() {
            if prev.is_file() {
                if let Some(curr) = self.current.take() {
                    self.planned_next = Some(curr);
                }
                self.current = Some(prev.clone());
                return Some(prev);
            }
        }
        self.advance_next()
    }

    fn force_current(&mut self, path: PathBuf) {
        if let Some(curr) = self.current.take() {
            if curr != path {
                self.history.push(curr);
            }
        }
        self.current = Some(path);
        if self.planned_next == self.current {
            self.planned_next = self.draw_candidate();
        }
    }
}

pub fn send_ipc_command(cmd: &IpcCommand) -> Result<()> {
    let sock_path = DaemonState::socket_path();
    let mut stream = UnixStream::connect(&sock_path)
        .context("Could not connect to wallpaper daemon socket (is the daemon running?)")?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let payload = serde_json::to_vec(cmd)?;
    stream.write_all(&payload)?;
    Ok(())
}

pub fn stop_daemon() -> Result<()> {
    if send_ipc_command(&IpcCommand::Stop).is_ok() {
        return Ok(());
    }
    if let Some(state) = DaemonState::load() {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(state.pid.to_string())
            .status();
    }
    let _ = fs::remove_file(DaemonState::socket_path());
    let _ = fs::remove_file(DaemonState::state_path());
    Ok(())
}

pub fn is_daemon_running() -> bool {
    DaemonState::load().is_some()
}

pub fn spawn_daemon_background() -> Result<()> {
    if is_daemon_running() {
        return Ok(());
    }
    let exe = std::env::current_exe().context("Failed to locate current executable")?;
    Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Failed to spawn background daemon")?;
    Ok(())
}

pub fn systemd_service_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("systemd/user/cachyos-wallpaper-slideshow.service")
}

pub fn is_systemd_autostart_enabled() -> bool {
    systemd_service_path().exists()
}

pub fn set_systemd_autostart(enable: bool) -> Result<()> {
    let service_path = systemd_service_path();
    if enable {
        if let Some(parent) = service_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let exe = std::env::current_exe().context("Failed to resolve executable path")?;
        let unit = format!(
            "[Unit]\n\
             Description=CachyOS Wallpaper Slideshow Daemon (Smooth Crossfade)\n\
             After=graphical-session.target\n\
             PartOf=graphical-session.target\n\n\
             [Service]\n\
             Type=simple\n\
             ExecStart=\"{}\" daemon\n\
             Restart=on-failure\n\
             RestartSec=3\n\n\
             [Install]\n\
             WantedBy=graphical-session.target\n",
            exe.display()
        );
        fs::write(&service_path, unit)?;
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        let _ = Command::new("systemctl")
            .args([
                "--user",
                "enable",
                "--now",
                "cachyos-wallpaper-slideshow.service",
            ])
            .status();
    } else {
        let _ = Command::new("systemctl")
            .args([
                "--user",
                "disable",
                "--now",
                "cachyos-wallpaper-slideshow.service",
            ])
            .status();
        if service_path.exists() {
            let _ = fs::remove_file(&service_path);
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
    }
    Ok(())
}

fn apply_wallpaper(
    renderer: &mut Option<WaylandRenderer>,
    preloader: &WallpaperPreloader,
    path: &Path,
    config: &SlideshowConfig,
    fade_secs: f32,
) -> PathBuf {
    let brightness = config.wallpaper_brightness(path);

    let cosmic_path = if let Some(wl) = renderer.as_mut() {
        let max_dims = wl.max_output_dims();
        match preloader.get_or_load(path, max_dims) {
            Ok(decoded) => match wl.transition_to(
                path,
                decoded,
                brightness,
                config.scaling_mode,
                config.fade_style,
                fade_secs,
                config.sync_cosmic_config,
            ) {
                Ok(resolved) => resolved,
                Err(err) => {
                    eprintln!("Wayland transition error: {err:#}");
                    let fallback = resolve_wallpaper_for_cosmic(path, brightness)
                        .unwrap_or_else(|_| path.to_path_buf());
                    if config.sync_cosmic_config {
                        let _ = sync_cosmic_background_file(&fallback, config.scaling_mode);
                    }
                    fallback
                }
            },
            Err(err) => {
                eprintln!("Failed to decode image {}: {err:#}", path.display());
                path.to_path_buf()
            }
        }
    } else {
        let fallback =
            resolve_wallpaper_for_cosmic(path, brightness).unwrap_or_else(|_| path.to_path_buf());
        if config.sync_cosmic_config {
            let _ = sync_cosmic_background_file(&fallback, config.scaling_mode);
        }
        fallback
    };

    cleanup_old_rendered_wallpapers(&cosmic_path);
    cosmic_path
}

fn renderer_max_dims(renderer: &Option<WaylandRenderer>) -> (u32, u32) {
    renderer
        .as_ref()
        .map(|wl| wl.max_output_dims())
        .unwrap_or((3840, 2160))
}

pub fn run_daemon() -> Result<()> {
    // If another instance is already running, exit cleanly
    if is_daemon_running() {
        return Ok(());
    }

    let sock_path = DaemonState::socket_path();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("Failed to bind IPC socket at {}", sock_path.display()))?;
    listener.set_nonblocking(true)?;

    let mut config = SlideshowConfig::load();
    let mut active_period = config.current_time_period();
    let existing_cosmic_wp = current_cosmic_wallpaper();
    let initial_brightness = existing_cosmic_wp
        .as_ref()
        .map(|p| config.wallpaper_brightness(p))
        .unwrap_or(0);

    let mut renderer = match WaylandRenderer::new(
        config.scaling_mode,
        existing_cosmic_wp.as_deref(),
        initial_brightness,
    ) {
        Ok(r) => Some(r),
        Err(err) => {
            eprintln!(
                "Wayland LayerShell unavailable ({err:#}), falling back to COSMIC config sync"
            );
            None
        }
    };

    let backend_info = renderer
        .as_ref()
        .map(|r| r.backend_info())
        .unwrap_or_else(|| "COSMIC Config Sync".to_string());

    let preloader = WallpaperPreloader::new();
    let mut playlist = RotationPlaylist::new(&config, active_period);
    let mut battery_paused = config.pause_on_battery && is_on_battery();
    let mut state = DaemonState {
        pid: std::process::id(),
        running: true,
        paused: config.paused,
        battery_paused,
        current_wallpaper: existing_cosmic_wp.clone(),
        next_wallpaper: playlist.planned_next.clone(),
        cycle_started_unix_ms: now_unix_ms(),
        cycle_duration_ms: 0,
        active_rotation_count: playlist.enabled.len(),
        active_period: Some(active_period),
        transitioning: false,
        backend_info,
        updated_unix_ms: now_unix_ms(),
    };

    let mut last_applied_brightness = initial_brightness;
    let mut active_cosmic_path: Option<PathBuf> = None;

    // Perform initial wallpaper setup if not paused (or if no existing wallpaper was set)
    if (!config.paused && !battery_paused) || existing_cosmic_wp.is_none() {
        if let Some(first_wp) = playlist.advance_next() {
            state.transitioning = true;
            state.current_wallpaper = Some(first_wp.clone());
            state.next_wallpaper = playlist.planned_next.clone();
            state.save();

            last_applied_brightness = config.wallpaper_brightness(&first_wp);
            active_cosmic_path = Some(apply_wallpaper(
                &mut renderer,
                &preloader,
                &first_wp,
                &config,
                config.fade_duration_secs,
            ));
            state.transitioning = false;
        }
    } else if let Some(existing) = existing_cosmic_wp {
        // Migrate any legacy ephemeral `/run/user/...` rendered wallpaper into persistent
        // `~/.cache/cachyos-wallpaper-slideshow` so `cosmic-greeter` can display it after reboot.
        if let Some(persisted) = persist_ephemeral_rendered_wallpaper(&existing) {
            if config.sync_cosmic_config {
                let _ = sync_cosmic_background_file(&persisted, config.scaling_mode);
            }
            cleanup_old_rendered_wallpapers(&persisted);
            state.current_wallpaper = Some(persisted.clone());
            active_cosmic_path = Some(persisted.clone());
            playlist.force_current(persisted);
        } else {
            playlist.force_current(existing);
        }
    }

    // Immediately pre-decode the next scheduled wallpaper in the background
    preloader.prefetch(
        playlist.planned_next.as_deref(),
        renderer_max_dims(&renderer),
    );

    let mut cycle_start = Instant::now();
    let mut current_target_duration = config.sample_next_duration();
    state.cycle_started_unix_ms = now_unix_ms();
    state.cycle_duration_ms = current_target_duration.as_millis() as u64;
    state.next_wallpaper = playlist.planned_next.clone();
    state.save();

    let mut last_config_mtime = fs::metadata(SlideshowConfig::config_path())
        .and_then(|m| m.modified())
        .ok();
    let mut last_period_check = Instant::now();

    loop {
        if let Some(wl) = renderer.as_mut() {
            let _ = wl.dispatch_pending();
        }

        // Check if config file was updated on disk
        let current_mtime = fs::metadata(SlideshowConfig::config_path())
            .and_then(|m| m.modified())
            .ok();
        let mut should_reload = false;
        if current_mtime != last_config_mtime && current_mtime.is_some() {
            last_config_mtime = current_mtime;
            should_reload = true;
        }

        // Collect all pending IPC commands so any queued `Reload` is applied before `Next`/`SetWallpaper`
        let mut pending_cmds = Vec::new();
        while let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = Vec::new();
            if stream.read_to_end(&mut buf).is_ok() {
                if let Ok(cmd) = serde_json::from_slice::<IpcCommand>(&buf) {
                    if matches!(cmd, IpcCommand::Reload) {
                        should_reload = true;
                    } else {
                        pending_cmds.push(cmd);
                    }
                }
            }
        }

        if should_reload {
            let new_cfg = SlideshowConfig::load();
            let timing_changed = (new_cfg.base_interval_secs() - config.base_interval_secs()).abs()
                > f64::EPSILON
                || new_cfg.randomize_interval != config.randomize_interval
                || (new_cfg.jitter_secs() - config.jitter_secs()).abs() > f64::EPSILON;
            let scaling_changed = new_cfg.scaling_mode != config.scaling_mode;

            config = new_cfg;
            active_period = config.current_time_period();
            playlist.rebuild(&config, active_period);
            let new_battery_paused = config.pause_on_battery && is_on_battery();
            let resumed_from_battery = battery_paused && !new_battery_paused;
            battery_paused = new_battery_paused;
            state.paused = config.paused;
            state.battery_paused = battery_paused;
            state.active_period = Some(active_period);
            state.active_rotation_count = playlist.enabled.len();
            state.next_wallpaper = playlist.planned_next.clone();

            // Skip automatic wallpaper swap if an explicit switch IPC command is already queued right behind
            let has_explicit_switch = pending_cmds.iter().any(|c| {
                matches!(
                    c,
                    IpcCommand::Next | IpcCommand::Prev | IpcCommand::SetWallpaper(_)
                )
            });

            let current_still_enabled = state
                .current_wallpaper
                .as_ref()
                .map(|c| playlist.enabled.contains(c))
                .unwrap_or(false);

            let curr_brightness = state
                .current_wallpaper
                .as_ref()
                .map(|p| config.wallpaper_brightness(p))
                .unwrap_or(0);
            let brightness_changed = curr_brightness != last_applied_brightness;

            if !has_explicit_switch {
                if !current_still_enabled && !playlist.enabled.is_empty() {
                    if let Some(next_wp) = playlist.advance_next() {
                        state.transitioning = true;
                        state.current_wallpaper = Some(next_wp.clone());
                        state.next_wallpaper = playlist.planned_next.clone();
                        state.save();

                        last_applied_brightness = config.wallpaper_brightness(&next_wp);
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &next_wp,
                            &config,
                            config.fade_duration_secs,
                        ));
                        state.transitioning = false;
                    }
                    cycle_start = Instant::now();
                    current_target_duration = config.sample_next_duration();
                    state.cycle_started_unix_ms = now_unix_ms();
                    state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                } else if brightness_changed || scaling_changed {
                    if let Some(curr) = state.current_wallpaper.clone() {
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &curr,
                            &config,
                            0.5,
                        ));
                        last_applied_brightness = curr_brightness;
                    }
                }
            }

            if timing_changed || resumed_from_battery {
                cycle_start = Instant::now();
                current_target_duration = config.sample_next_duration();
                state.cycle_started_unix_ms = now_unix_ms();
                state.cycle_duration_ms = current_target_duration.as_millis() as u64;
            }
            preloader.prefetch(
                playlist.planned_next.as_deref(),
                renderer_max_dims(&renderer),
            );
            state.save();
        }

        // Process non-reload IPC commands
        for cmd in pending_cmds {
            match cmd {
                IpcCommand::Reload => {}
                IpcCommand::TogglePause => {
                    config.paused = !config.paused;
                    let _ = config.save();
                    last_config_mtime = fs::metadata(SlideshowConfig::config_path())
                        .and_then(|m| m.modified())
                        .ok();
                    state.paused = config.paused;
                    if !config.paused {
                        if active_cosmic_path.is_none() {
                            if let Some(curr) = state.current_wallpaper.clone() {
                                if curr.is_file() {
                                    last_applied_brightness = config.wallpaper_brightness(&curr);
                                    active_cosmic_path = Some(apply_wallpaper(
                                        &mut renderer,
                                        &preloader,
                                        &curr,
                                        &config,
                                        0.0,
                                    ));
                                }
                            }
                        }
                        cycle_start = Instant::now();
                        current_target_duration = config.sample_next_duration();
                        state.cycle_started_unix_ms = now_unix_ms();
                        state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                    }
                    state.save();
                }
                IpcCommand::Next => {
                    if let Some(next_wp) = playlist.advance_next() {
                        state.transitioning = true;
                        state.current_wallpaper = Some(next_wp.clone());
                        state.next_wallpaper = playlist.planned_next.clone();
                        state.save();

                        last_applied_brightness = config.wallpaper_brightness(&next_wp);
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &next_wp,
                            &config,
                            config.fade_duration_secs,
                        ));

                        state.transitioning = false;
                        cycle_start = Instant::now();
                        current_target_duration = config.sample_next_duration();
                        state.cycle_started_unix_ms = now_unix_ms();
                        state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                        state.save();

                        preloader.prefetch(
                            playlist.planned_next.as_deref(),
                            renderer_max_dims(&renderer),
                        );
                    }
                }
                IpcCommand::Prev => {
                    if let Some(prev_wp) = playlist.advance_prev() {
                        state.transitioning = true;
                        state.current_wallpaper = Some(prev_wp.clone());
                        state.next_wallpaper = playlist.planned_next.clone();
                        state.save();

                        last_applied_brightness = config.wallpaper_brightness(&prev_wp);
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &prev_wp,
                            &config,
                            config.fade_duration_secs,
                        ));

                        state.transitioning = false;
                        cycle_start = Instant::now();
                        current_target_duration = config.sample_next_duration();
                        state.cycle_started_unix_ms = now_unix_ms();
                        state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                        state.save();

                        preloader.prefetch(
                            playlist.planned_next.as_deref(),
                            renderer_max_dims(&renderer),
                        );
                    }
                }
                IpcCommand::SetWallpaper(target_path) => {
                    if target_path.is_file() {
                        playlist.force_current(target_path.clone());
                        state.transitioning = true;
                        state.current_wallpaper = Some(target_path.clone());
                        state.next_wallpaper = playlist.planned_next.clone();
                        state.save();

                        last_applied_brightness = config.wallpaper_brightness(&target_path);
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &target_path,
                            &config,
                            config.fade_duration_secs,
                        ));

                        state.transitioning = false;
                        cycle_start = Instant::now();
                        current_target_duration = config.sample_next_duration();
                        state.cycle_started_unix_ms = now_unix_ms();
                        state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                        state.save();

                        preloader.prefetch(
                            playlist.planned_next.as_deref(),
                            renderer_max_dims(&renderer),
                        );
                    }
                }
                IpcCommand::Stop => {
                    let _ = fs::remove_file(&sock_path);
                    let _ = fs::remove_file(DaemonState::state_path());
                    return Ok(());
                }
            }
        }

        // Check every second:
        // 1. Lazily attach WaylandRenderer if early login autostart beat the compositor socket
        // 2. Whether battery power status changed (for Pause Timer on Battery)
        // 3. Whether local clock crossed between Day and Night
        // 4. Whether COSMIC's active background config drifted (e.g. theme bundle switch or
        //    COSMIC Settings overwrite) while our daemon is active, and re-assert our wallpaper.
        if last_period_check.elapsed() >= Duration::from_secs(1) {
            last_period_check = Instant::now();

            if renderer.is_none() {
                let curr_wp = state.current_wallpaper.as_deref();
                let curr_b = curr_wp
                    .map(|p| config.wallpaper_brightness(p))
                    .unwrap_or(last_applied_brightness);
                if let Ok(r) = WaylandRenderer::new(config.scaling_mode, curr_wp, curr_b) {
                    state.backend_info = r.backend_info();
                    renderer = Some(r);
                    preloader.prefetch(
                        playlist.planned_next.as_deref(),
                        renderer_max_dims(&renderer),
                    );
                    state.save();
                }
            }

            let new_battery_paused = config.pause_on_battery && is_on_battery();
            if new_battery_paused != battery_paused {
                let resumed_from_battery = battery_paused && !new_battery_paused;
                battery_paused = new_battery_paused;
                state.battery_paused = battery_paused;
                if resumed_from_battery {
                    cycle_start = Instant::now();
                    current_target_duration = config.sample_next_duration();
                    state.cycle_started_unix_ms = now_unix_ms();
                    state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                }
                state.save();
            }

            let now_period = config.current_time_period();
            if now_period != active_period {
                active_period = now_period;
                playlist.rebuild(&config, active_period);
                state.active_period = Some(active_period);
                state.active_rotation_count = playlist.enabled.len();
                state.next_wallpaper = playlist.planned_next.clone();

                let current_matches_new_period = state
                    .current_wallpaper
                    .as_ref()
                    .map(|c| playlist.enabled.contains(c))
                    .unwrap_or(false);

                // Smoothly switch right away if the current wallpaper belonged exclusively to the previous period
                if !config.paused
                    && !battery_paused
                    && !current_matches_new_period
                    && !playlist.enabled.is_empty()
                {
                    if let Some(next_wp) = playlist.advance_next() {
                        state.transitioning = true;
                        state.current_wallpaper = Some(next_wp.clone());
                        state.next_wallpaper = playlist.planned_next.clone();
                        state.save();

                        last_applied_brightness = config.wallpaper_brightness(&next_wp);
                        active_cosmic_path = Some(apply_wallpaper(
                            &mut renderer,
                            &preloader,
                            &next_wp,
                            &config,
                            config.fade_duration_secs,
                        ));
                        state.transitioning = false;
                    }
                    cycle_start = Instant::now();
                    current_target_duration = config.sample_next_duration();
                    state.cycle_started_unix_ms = now_unix_ms();
                    state.cycle_duration_ms = current_target_duration.as_millis() as u64;
                }
                preloader.prefetch(
                    playlist.planned_next.as_deref(),
                    renderer_max_dims(&renderer),
                );
                state.save();
            }

            // Re-assert ownership of COSMIC's active background config if anything external overwrote it
            if config.sync_cosmic_config {
                if let Some(expected_path) = active_cosmic_path.clone() {
                    let target_path = if expected_path.is_file() {
                        expected_path
                    } else if let Some(curr) = state.current_wallpaper.as_deref() {
                        let b = config.wallpaper_brightness(curr);
                        match resolve_wallpaper_for_cosmic(curr, b) {
                            Ok(rebuilt) => {
                                active_cosmic_path = Some(rebuilt.clone());
                                rebuilt
                            }
                            Err(_) => expected_path,
                        }
                    } else {
                        expected_path
                    };

                    if target_path.is_file() {
                        let _ = ensure_cosmic_background_synced(&target_path, config.scaling_mode);
                    }
                }
            }
        }

        // Check rotation timer
        if !config.paused
            && !battery_paused
            && !playlist.enabled.is_empty()
            && cycle_start.elapsed() >= current_target_duration
        {
            if let Some(next_wp) = playlist.advance_next() {
                state.transitioning = true;
                state.current_wallpaper = Some(next_wp.clone());
                state.next_wallpaper = playlist.planned_next.clone();
                state.save();

                last_applied_brightness = config.wallpaper_brightness(&next_wp);
                active_cosmic_path = Some(apply_wallpaper(
                    &mut renderer,
                    &preloader,
                    &next_wp,
                    &config,
                    config.fade_duration_secs,
                ));
                state.transitioning = false;
            }
            cycle_start = Instant::now();
            current_target_duration = config.sample_next_duration();
            state.cycle_started_unix_ms = now_unix_ms();
            state.cycle_duration_ms = current_target_duration.as_millis() as u64;
            state.next_wallpaper = playlist.planned_next.clone();
            state.save();

            preloader.prefetch(
                playlist.planned_next.as_deref(),
                renderer_max_dims(&renderer),
            );
        }

        std::thread::sleep(Duration::from_millis(25));
    }
}

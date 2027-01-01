# CachyOS Wallpaper Slideshow — Technical Handoff

> **Last updated:** 2027-01-01  
> **Project root:** `/home/marci/Documents/Projects/CachyosWallpaperSlideshow`  
> **Binary:** `target/release/cachyos-wallpaper-slideshow` (symlinked at `~/.local/bin/cachyos-wallpaper-slideshow`)  
> **Status:** Clean release build, 13/13 unit tests passing, verified live on COSMIC 1.12 (`cosmic-comp` / `cosmic-bg` 1.12.0).

---

## 1. Project Purpose & Target Environment

`cachyos-wallpaper-slideshow` is a Rust Wayland wallpaper slideshow manager with an `egui`/`eframe` desktop GUI and a background crossfading daemon tailored for **CachyOS Linux** running the **COSMIC desktop (1.12+)**.

- **Target display & hardware (primary test system):**
  - OS: CachyOS Linux, COSMIC 1.12 (`cosmic-comp 1:1.12.0`, `cosmic-bg 1:1.12.0`)
  - Display: `eDP-1`, `2880×1800 @ 120 Hz`, 175% fractional scale (`210/120`, logical `1646×1029`)
  - CPU: Intel Core Ultra 7 356H (16 logical CPUs)
  - Typical user wallpapers include very high-resolution smartphone photos (e.g., 37.5 MP `8160×4592` and 150 MP `16320×9180` JPEGs) with per-wallpaper brightness adjustments.

### Core Design Principle: Zero Idle Overlay + COSMIC Hand-off
While idle between transitions, the daemon owns **no Wayland layer surfaces** and lets native `cosmic-bg` render the static wallpaper on `Layer::Background` (ensuring lock screen, overview/workspaces, and COSMIC UI remain 100% consistent and idle memory/GPU overhead stays minimal). During a transition, the daemon temporarily spawns a `Layer::Bottom` surface above `cosmic-bg`, performs a VSync-locked GPU crossfade, syncs `cosmic-bg` underneath, waits for `cosmic-bg` to commit, and then cleanly unmaps its temporary surfaces.

---

## 2. Repository & Module Map

| File | Responsibility |
| --- | --- |
| `Cargo.toml` | Rust 2021 binary crate (`eframe`/`egui` 0.31, `smithay-client-toolkit` 0.19, `wayland-client` 0.31, `image` 0.25, `rayon` 1.10, `libc`, `clap`, `serde`/`serde_json`). Note: `smithay-client-toolkit` 0.19 already re-exports `wayland-protocols` 0.32 (`wp::alpha_modifier`, `wp::viewporter`, `wp::fractional_scale`), so no extra protocol crates are needed. |
| `src/main.rs` | CLI (`clap`) entrypoint (`gui` [default], `daemon`, `next`, `prev`, `toggle-pause`, `reload`, `stop`, `status`) and unit test suite (`#[cfg(test)] mod tests`). |
| `src/config.rs` | Persistent config (`SlideshowConfig`), runtime state (`DaemonState`), IPC command enum (`IpcCommand`), Day/Night time period math, brightness LUT (`create_brightness_lut`), fast display-capped brightness PNG writer (`write_brightness_adjusted_rgb_for_cosmic`), and all **COSMIC 1.12+ config sync / detection / atomic write / `cosmic-bg` commit detection** logic. |
| `src/daemon.rs` | Long-running slideshow daemon (`run_daemon`), Unix socket IPC server, config mtime watcher, `WallpaperPreloader` (async pre-decoder + 3-entry MRU cache), `RotationPlaylist` (Sequential / Shuffle + history + Day/Night filtering), systemd user unit helpers, and the 1-second active COSMIC ownership guard. |
| `src/wayland.rs` | `DecodedWallpaper` (parallel Rayon box-area/bilinear downscaler & single-pass `Xrgb8888` + inline brightness LUT renderer), `WaylandRenderer` / `WaylandLayerState` (GPU `wp_alpha_modifier_v1` + `wl_subsurface` VSync crossfade, HiDPI `wp_fractional_scale_v1` + `wp_viewporter`, double-buffered CPU fallback, `cached_from_buffers`, and persistent `CosmicSyncWorker` thread). |
| `src/gui.rs` | `eframe`/`egui` control panel for managing wallpaper list, per-wallpaper brightness (`-100..=100`), Day/Night/Always schedules, fade style (`Smooth Crossfade` / `Center Expand` / `Soft Directional Wipe` / `Random` + `🎲 Random` toggle button), scaling mode (`Zoom`/`Fit`/`Stretch`), fade duration, interval + jitter, daemon start/stop/pause, animated **Pause Timer on Battery** toggle button, and immediate `Fade Next`/`Prev`/`SetWallpaper` triggers. |

---

## 3. Core Mechanics & Invariants

### 3.1 Wayland Crossfade Pipeline (`src/wayland.rs`)

#### Protocol Bindings
`WaylandRenderer::new` connects to the Wayland display and binds:
- Required: `wl_compositor`, `wl_shm`, `zwlr_layer_shell_v1`, `wl_output` (via SCTK).
- Optional (all available on `cosmic-comp` 1.12):
  - `wl_subcompositor`
  - `wp_alpha_modifier_v1`
  - `wp_viewporter`
  - `wp_fractional_scale_manager_v1`

`backend_info()` reports:
- `"Hardware GPU Crossfade (wp_alpha_modifier + VSync) + COSMIC Hand-off"` when both `wp_alpha_modifier_v1` and `wl_subcompositor` are bound.
- `"VSync CPU Crossfade + COSMIC Hand-off (Zero Idle Overlay)"` otherwise.

#### HiDPI / Physical Resolution Rendering
- On surface creation (`create_surface_for_output`), a `wp_viewport` and `wp_fractional_scale_v1` are attached to each `Layer::Bottom` surface.
- `compute_physical_size` calculates `phys = (logical * scale_120) / 120` (e.g., `1646×1029 * 210 / 120 = 2880×1800`) and sets `wp_viewport::set_destination(logical_w, logical_h)` on both the base surface and fading subsurface.
- This guarantees pixel-for-pixel sharpness matching `cosmic-bg` with zero blur-to-sharp snap on hand-off.

#### Transition Lifecycle (`WaylandRenderer::transition_to`)
1. **Spawn & configure**: Creates temporary `Layer::Bottom` surfaces (anchor all edges, `exclusive_zone = -1`, `KeyboardInteractivity::None`, empty `wl_region` input region so mouse clicks/scrolls pass straight through) and performs a `roundtrip` to receive `configure` + `PreferredScale`.
2. **Mount frame 0.0 (`mount_initial_frames`)**:
   - Reuses `cached_from_buffers` for the `from` `Xrgb8888` pixels when `(phys_w, phys_h, scaling_mode, from_brightness)` match the previous transition (**0 ms `from` prep**).
   - Scales `to` in a single parallel Rayon pass (`scale_to_xrgb8888`) directly from compact RGB8 + inline brightness LUT to `Xrgb8888` (`[B, G, R, 255]`).
   - Allocates a `SlotPool` of size `byte_len * 2`.
   - **HW path (`FadeStyle::Crossfade` + `wp_alpha_modifier_v1`)**: Allocates a 2-slot `SlotPool`, uploads `from` to base `Layer::Bottom` surface and `to` to a desync `wl_subsurface` (`place_above(base_wl)`, `set_position(0, 0)`, empty input region, matching `wp_viewport`, `wp_alpha_modifier_surface_v1::set_multiplier(0)`). Commits subsurface then base surface, then `roundtrip` so frame 0.0 is guaranteed latched before `cosmic-bg` changes.
   - **Radial / CPU path (`FadeStyle::CenterExpand` or compositors without `wp_alpha_modifier_v1`)**: Allocates a triple-buffered 3-slot `SlotPool` on `Layer::Bottom` and renders each VSync frame via `blend_center_expand_xrgb8888` (parallel Rayon row-span `memcpy` outside/inside the ring + quintic-feathered radial bloom expanding from screen center to corners) `blend_soft_wipe_xrgb8888` (precomputed L1-cached horizontal quintic-feathered wipe), or `blend_xrgb8888`.
3. **Background COSMIC sync**: Records `cosmic-bg` state file mtime and submits `(original_path, wallpaper.clone(), brightness, scaling_mode)` to the single persistent `CosmicSyncWorker` thread. Any brightness PNG encoding and COSMIC config writes run concurrently while the fade plays.
4. **VSync-driven crossfade loop**:
   - Sets `state.active_fade` and calls `arm_initial_frame_callbacks(&qh)` **after** the frame 0.0 `roundtrip` (critical: arming before `roundtrip` can fire and drop the first callback while `active_fade` is still `None`).
   - Loops using `poll_and_dispatch(remaining_ms)`: flushes outgoing requests, calls `self.conn.as_fd().as_raw_fd()` + `self.conn.prepare_read()` + `libc::poll(POLLIN)` + `guard.read()` + `dispatch_pending()`.
   - **Critical invariant**: Always read from the Wayland socket via `prepare_read().read()` during the loop; omitting this leaves `wl_buffer::release` unread and causes `SlotPool` to grow unboundedly (historical 2.9 GB leak).
   - `CompositorHandler::frame` computes `progress = elapsed / duration`, applies quintic `smootherstep(t) = 6t^5 - 15t^4 + 10t^3`, updates `sub.alpha.set_multiplier(alpha_multiplier(eased))`, marks `damage_buffer`, chains the next `wl_surface::frame`, and commits.
   - A 25 ms safety nudge ensures fades never stall even if a compositor throttles frame callbacks on a 0-alpha or occluded output.
5. **Final 100% frame**: Clears `active_fade`, commits `progress = 1.0`, flushes and roundtrips.
6. **Cache `to` buffer**: Moves `surf.to_pixels` into `cached_from_buffers` for the next transition's `from` frame.
7. **Wait for `cosmic-bg` hand-off**: Joins the `CosmicSyncWorker` reply channel and calls `wait_for_cosmic_bg_commit(..., Duration::from_millis(8000))` while still displaying the 100% frame on `Layer::Bottom`.
8. **Teardown**: Drops all temporary `OutputSurface` / `HwFadeSubsurface` / `SlotPool` objects, flushes, roundtrips, and calls `trim_glibc_heap()`.

---

### 3.2 COSMIC 1.12+ Compatibility & Ownership Mechanics (`src/config.rs`, `src/daemon.rs`)

COSMIC 1.12 (`cosmic-bg 1.12.0`) introduced major background config changes that broke older wallpaper tools. All of these are now handled:

1. **Per-theme background namespaces**:
   - COSMIC 1.12 watches `~/.config/cosmic/com.system76.CosmicBackground.Dark/v1/` or `.Light/v1/` depending on `~/.config/cosmic/com.system76.CosmicTheme.Mode/v1/is_dark` (instead of the legacy `com.system76.CosmicBackground/v1/`).
   - `cosmic_uses_per_mode_backgrounds()` detects 1.12+ automatically.
   - `sync_cosmic_background_file` atomically writes `same-on-all` (`true`) and `all` to **Dark, Light, and (if present) legacy** directories so toggling Dark/Light mode never reverts the wallpaper.
2. **Atomic writes that `cosmic-config` watchers accept**:
   - `cosmic-config` watches directories via `notify` and ignores temp files prefixed with `.atomicwrite`.
   - `atomic_write_cosmic_file` writes to `.atomicwrite-<pid>-<seq>` in the same directory and atomically `fs::rename`s it over `all` / `same-on-all`.
3. **RON `Entry` format (`format_cosmic_background_entry`)**:
   - Writes `transition_duration: 0`, `rotation_frequency: 0`, `filter_by_theme: false`, `filter_method: Lanczos`, `sampling_method: Alphanumeric`.
   - `ScalingMode::Fit` writes `Fit((0.055, 0.063, 0.086))` (matching `WaylandRenderer`'s `rgb(14, 16, 22)` letterbox background).
4. **Compact persistent JPEG cache for brightness-adjusted / oversized wallpapers & fast `cosmic-greeter` login**:
   - `cosmic-bg` skips reloading if the `source: Path(...)` string hasn't changed, and `cosmic-greeter-daemon` (running as `root` on the login screen after reboot) reads the last wallpaper path from `~/.local/state/cosmic/com.system76.CosmicBackground/v1/wallpapers` and sends the raw file bytes over system D-Bus to `cosmic-greeter`.
   - `write_brightness_adjusted_rgb_for_cosmic` writes a display-sized `quality = 92` JPEG (~0.8–1.2 MB vs ~22 MB for fast PNG) to `$XDG_CACHE_HOME/cachyos-wallpaper-slideshow/rendered_wallpaper_<pid>_<seq>.jpg`, eliminating D-Bus transfer stalls on the login screen and speeding up `cosmic-bg` startup decoding to ~12 ms. Oversized `brightness == 0` files (> 2 MB or larger than display dims) are also cached as compact display-sized JPEGs.
   - `cleanup_old_rendered_wallpapers` deletes stale `.jpg` and legacy `.png` files in both `~/.cache` and legacy `$XDG_RUNTIME_DIR` after each transition, leaving only the single active wallpaper on disk.
5. **Commit detection (`wait_for_cosmic_bg_commit`)**:
   - Polls `~/.local/state/cosmic/com.system76.CosmicBackground/v1/wallpapers` for mtime advancement and matching canonical path (up to 8 s) before unmapping `Layer::Bottom`, preventing any flicker or reversion during `cosmic-bg`'s decode.
6. **1-second active ownership guard (`daemon.rs`)**:
   - Every second while the daemon is active and `sync_cosmic_config` is enabled, `ensure_cosmic_background_synced` checks if COSMIC's active background config drifted (e.g., overwritten by COSMIC Settings or a theme bundle) and re-asserts the daemon's active wallpaper.

---

### 3.3 Image Preloading, Memory & Performance Mechanics

- **Display-capped decoding (`DecodedWallpaper::load_for_max_dims`)**:
  - Uses `WaylandRenderer::max_output_dims()` (e.g., `2880×1800`) to immediately downscale oversized images right after `image::open` via parallel Rayon box-area averaging (preserving full sharpness for `Zoom`, `Fit`, and `Stretch`).
  - A 150 MP photo (`16320×9180`, ~450 MB RGB) is shrunk immediately to `3200×1800` (~17 MB RGB), then `raw_rgb` is dropped and `trim_glibc_heap()` runs.
- **Background Preloader (`WallpaperPreloader` in `src/daemon.rs`)**:
  - Single worker thread with `Mutex` + `Condvar`.
  - Holds an MRU cache of up to **3** `(PathBuf, (u32, u32), DecodedWallpaper)` entries (~50 MB max).
  - Deduplicates in-flight decodes: if the user triggers a transition while the worker is already decoding that file, `get_or_load` waits on the `Condvar` instead of decoding twice.
- **Persistent `CosmicSyncWorker` + `malloc_trim(0)` (`src/wayland.rs`)**:
  - **Important historical pitfall:** Spawning a fresh `std::thread::spawn` per transition caused glibc malloc to allocate a new ~51 MB per-thread arena on every transition (growing linearly toward several GB).
  - Replacing per-transition spawns with a single persistent `CosmicSyncWorker` thread + calling `malloc_trim(0)` (`#[cfg(target_env = "gnu")]`) keeps steady-state RSS completely flat at **~102 MB** across unlimited transitions.

---

### 3.4 Runtime Paths, IPC & Config Schema

| Path | Purpose |
| --- | --- |
| `~/.config/cachyos-wallpaper-slideshow/config.json` | Persistent `SlideshowConfig` (wallpaper entries with `path`, `enabled`, `brightness`, `schedule`; `interval_value`/`unit`, `randomize_interval`, `jitter_value`, `order_mode`, `fade_style` (`Crossfade` | `CenterExpand` | `SoftWipe` | `Random`), `fade_duration_secs`, `scaling_mode`, `paused`, `pause_on_battery`, `sync_cosmic_config`, `day_start_minutes`, `night_start_minutes`). |
| `$XDG_RUNTIME_DIR/cachyos-wallpaper-slideshow.sock` | Unix domain socket accepting JSON-serialized `IpcCommand` (`Next`, `Prev`, `TogglePause`, `Reload`, `SetWallpaper(PathBuf)`, `Stop`). |
| `$XDG_RUNTIME_DIR/cachyos-wallpaper-slideshow-state.json` | Live `DaemonState` polled by CLI `status` and GUI (`pid`, `running`, `paused`, `battery_paused`, `current_wallpaper`, `next_wallpaper`, `queued_target`, `queued_skips`, `cycle_started_unix_ms`, `cycle_duration_ms`, `active_rotation_count`, `active_period`, `transitioning`, `backend_info`). |
| `$XDG_CACHE_HOME/cachyos-wallpaper-slideshow/rendered_wallpaper_<pid>_<seq>.jpg` | Persistent display-sized q=92 JPEG (~0.8–1.2 MB) handed to `cosmic-bg` and read by `cosmic-greeter-daemon` on the login screen after reboot (stale `.jpg`/`.png` files cleaned up automatically). |
| `~/.config/systemd/user/cachyos-wallpaper-slideshow.service` | Optional systemd user service managed via GUI autostart toggle (`set_systemd_autostart`). |

---

## 4. Build, Test & Benchmark Reference

```bash
# Run unit tests (12 tests covering interval jitter, smoothstep/smootherstep, center-expand radial fade,
# soft directional wipe, random fade resolution, alpha_multiplier, DecodedWallpaper downscale/XRGB/Zoom/Fit/Stretch/brightness,
# brightness LUT, Day/Night boundaries, sysfs battery detection, persistent cache cleanup, and COSMIC 1.12 RON formatting)
cargo test

# Build release binary (used directly via ~/.local/bin/cachyos-wallpaper-slideshow symlink)
cargo build --release

# CLI checks
./target/release/cachyos-wallpaper-slideshow status
./target/release/cachyos-wallpaper-slideshow next
./target/release/cachyos-wallpaper-slideshow prev
./target/release/cachyos-wallpaper-slideshow stop
```

### Latest Verified Live Benchmark (COSMIC 1.12, `eDP-1` 2880×1800 @ 120 Hz, `fade = 1.6s`)
Alternating 150 MP (`-23%` brightness) and 37.5 MP (`-10%` brightness) wallpapers across 6 transitions (`next`, `next`, `prev`, `next`, `next`, `prev`):
- **Backend:** `Hardware GPU Crossfade (wp_alpha_modifier + VSync) + COSMIC Hand-off`
- **IPC ack / fade start latency:** `19–54 ms`
- **End-to-end transition time:** `1688–1743 ms` (~90–140 ms overhead on top of 1600 ms fade, including SHM upload, brightness PNG encode, and `cosmic-bg` commit wait)
- **Memory:** `~102 MB` steady `VmRSS` (`VmHWM ~503 MB` during initial 150 MP JPEG decode, immediately reclaimed), `9` open FDs, `0` leaked SHM mappings, empty stderr.

---

## 5. Known Nuances & Caveats for Future Work

- **Cold back-to-back clicks on uncached 150 MP images**: `preloader.prefetch(playlist.planned_next)` runs right *after* `apply_wallpaper` completes. Normal timer cycles and spaced manual clicks hit the cache in ~0 ms; rapid-fire back-to-back clicks on a brand-new 150 MP wallpaper not yet in the 3-entry MRU cache will wait ~1 s for `image::open` + parallel downscale. (If desired in the future, `preloader.prefetch(playlist.planned_next)` could be moved right *before* `apply_wallpaper` to overlap decoding of the next-next image with the current GPU fade.)
- **Startup detection when last wallpaper was a tmpfs rendered PNG**: On daemon restart, `current_cosmic_wallpaper()` may read the previous run's `rendered_wallpaper_<pid>_<seq>.png` from COSMIC's config (which isn't in `playlist.enabled` by path); this works fine for fading into the first enabled wallpaper, though the first `status` shows that tmpfs path until the first transition runs.
- **Background process lifetimes in agent shells**: Non-interactive test shells terminate backgrounded `daemon &` processes on shell exit; live daemon tests should start, benchmark, inspect, and stop the daemon within a single command invocation.
- **Uncommitted changes**: Recent COSMIC 1.12, performance overhaul, and `FadeStyle::CenterExpand` changes are currently unstaged in git (`src/config.rs`, `src/daemon.rs`, `src/gui.rs`, `src/main.rs`, `src/wayland.rs`, plus this `handoff.md`).

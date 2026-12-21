use crate::config::{
    cosmic_bg_state_wallpapers_path, create_brightness_lut, sync_cosmic_background_file,
    wait_for_cosmic_bg_commit, write_brightness_adjusted_rgb_for_cosmic, FadeStyle, ScalingMode,
    DIRECT_COSMIC_MAX_BYTES,
};
use anyhow::{Context, Result};
use image::DynamicImage;
use rayon::prelude::*;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_layer, delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    reexports::protocols::wp::{
        alpha_modifier::v1::client::{wp_alpha_modifier_surface_v1, wp_alpha_modifier_v1},
        fractional_scale::v1::client::{wp_fractional_scale_manager_v1, wp_fractional_scale_v1},
        viewporter::client::{wp_viewport, wp_viewporter},
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        wlr_layer::{
            Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
            LayerSurfaceConfigure,
        },
        WaylandSurface,
    },
    shm::{
        slot::{Buffer, SlotPool},
        Shm, ShmHandler,
    },
};
use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use wayland_client::{
    delegate_noop,
    globals::registry_queue_init,
    protocol::{wl_output, wl_shm, wl_subcompositor, wl_subsurface, wl_surface},
    Connection, Dispatch, EventQueue, QueueHandle,
};

#[cfg(target_env = "gnu")]
#[inline]
fn trim_glibc_heap() {
    extern "C" {
        fn malloc_trim(pad: usize) -> libc::c_int;
    }
    unsafe {
        let _ = malloc_trim(0);
    }
}

#[cfg(not(target_env = "gnu"))]
#[inline]
fn trim_glibc_heap() {}

/// Quintic smootherstep easing (`6t^5 - 15t^4 + 10t^3`) for zero-jerk visual crossfades.
#[inline]
pub fn smootherstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    (t * t * t * (t * (t * 6.0 - 15.0) + 10.0)).clamp(0.0, 1.0)
}

/// Converts a normalized alpha in `[0.0, 1.0]` to `wp_alpha_modifier_v1`'s `u32` multiplier.
#[inline]
pub fn alpha_multiplier(alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0) as f64;
    (a * u32::MAX as f64).round().clamp(0.0, u32::MAX as f64) as u32
}

/// Downscales an RGB8 image in parallel across all CPU cores using exact box/area averaging
/// (for >2x reduction) or bilinear interpolation (for milder reductions).
fn resize_rgb_parallel(src: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);
    let mut dst = vec![0u8; (dst_w as usize) * (dst_h as usize) * 3];
    if src_w == 0 || src_h == 0 || src.len() < (src_w as usize) * (src_h as usize) * 3 {
        return dst;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_stride = sw * 3;
    let dst_stride = dw * 3;

    if sw > dw * 2 || sh > dh * 2 {
        // Exact box/area averaging: anti-aliased, crisp, cache-friendly integer math
        let x_bounds: Vec<(usize, usize)> = (0..dw)
            .map(|dx| {
                let x0 = (dx * sw) / dw;
                let x1 = (((dx + 1) * sw) / dw).max(x0 + 1).min(sw);
                (x0, x1)
            })
            .collect();

        dst.par_chunks_exact_mut(dst_stride)
            .enumerate()
            .for_each(|(dy, dst_row)| {
                let y0 = (dy * sh) / dh;
                let y1 = (((dy + 1) * sh) / dh).max(y0 + 1).min(sh);
                let y_count = y1 - y0;

                for (dx, &(x0, x1)) in x_bounds.iter().enumerate() {
                    let count = (y_count * (x1 - x0)) as u32;
                    let half = count >> 1;
                    let mut r_sum = 0u32;
                    let mut g_sum = 0u32;
                    let mut b_sum = 0u32;

                    for sy in y0..y1 {
                        let row_off = sy * src_stride;
                        for sx in x0..x1 {
                            let idx = row_off + sx * 3;
                            r_sum += src[idx] as u32;
                            g_sum += src[idx + 1] as u32;
                            b_sum += src[idx + 2] as u32;
                        }
                    }

                    let out = dx * 3;
                    dst_row[out] = ((r_sum + half) / count) as u8;
                    dst_row[out + 1] = ((g_sum + half) / count) as u8;
                    dst_row[out + 2] = ((b_sum + half) / count) as u8;
                }
            });
    } else {
        // Parallel fixed-point bilinear interpolation
        let x_map: Vec<(usize, usize, u32)> = (0..dw)
            .map(|dx| {
                let fx = ((dx as f64 + 0.5) * (sw as f64) / (dw as f64) - 0.5)
                    .clamp(0.0, (sw - 1) as f64);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(sw - 1);
                let wx = ((fx - x0 as f64) * 256.0).round() as u32;
                (x0 * 3, x1 * 3, wx)
            })
            .collect();

        dst.par_chunks_exact_mut(dst_stride)
            .enumerate()
            .for_each(|(dy, dst_row)| {
                let fy = ((dy as f64 + 0.5) * (sh as f64) / (dh as f64) - 0.5)
                    .clamp(0.0, (sh - 1) as f64);
                let y0 = fy.floor() as usize;
                let y1 = (y0 + 1).min(sh - 1);
                let wy = ((fy - y0 as f64) * 256.0).round() as u32;
                let inv_wy = 256 - wy;

                let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
                let row1 = &src[y1 * src_stride..(y1 + 1) * src_stride];

                for (dx, &(x0, x1, wx)) in x_map.iter().enumerate() {
                    let inv_wx = 256 - wx;
                    let w00 = inv_wx * inv_wy;
                    let w10 = wx * inv_wy;
                    let w01 = inv_wx * wy;
                    let w11 = wx * wy;

                    let out = dx * 3;
                    for c in 0..3 {
                        let v = (row0[x0 + c] as u32 * w00
                            + row0[x1 + c] as u32 * w10
                            + row1[x0 + c] as u32 * w01
                            + row1[x1 + c] as u32 * w11
                            + 32768)
                            >> 16;
                        dst_row[out + c] = v as u8;
                    }
                }
            });
    }

    dst
}

/// Compact pre-decoded RGB8 image capped to the connected outputs' maximum required resolution
/// so multi-output scaling and brightness adjustments are fast and low-memory.
#[derive(Clone)]
pub struct DecodedWallpaper {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGB8 pixels (`width * height * 3` bytes).
    pub rgb: Arc<Vec<u8>>,
}

impl DecodedWallpaper {
    /// Loads and decodes a wallpaper image, immediately downscaling oversized photos (e.g.
    /// 50–200 MP smartphone JPEGs) in parallel across all CPU cores to the exact resolution
    /// needed to preserve 100% native sharpness across Zoom, Fit, and Stretch modes.
    pub fn load_for_max_dims(path: &Path, max_w: u32, max_h: u32) -> Result<Self> {
        let img = image::open(path)
            .with_context(|| format!("Failed to decode wallpaper image: {}", path.display()))?;
        Ok(Self::from_dynamic_image(img, max_w, max_h))
    }

    pub fn from_dynamic_image(img: DynamicImage, max_w: u32, max_h: u32) -> Self {
        let (src_w, src_h, raw_rgb) = match img {
            DynamicImage::ImageRgb8(buf) => {
                let (w, h) = buf.dimensions();
                (w, h, buf.into_raw())
            }
            DynamicImage::ImageRgba8(buf) => {
                let (w, h) = buf.dimensions();
                let raw_rgba = buf.into_raw();
                let mut rgb = vec![0u8; (w as usize) * (h as usize) * 3];
                rgb.par_chunks_exact_mut(3)
                    .zip(raw_rgba.par_chunks_exact(4))
                    .for_each(|(dst, src)| {
                        let a = src[3] as u32;
                        if a == 255 {
                            dst[0] = src[0];
                            dst[1] = src[1];
                            dst[2] = src[2];
                        } else {
                            let inv = 255 - a;
                            dst[0] = ((src[0] as u32 * a + 14 * inv + 127) / 255) as u8;
                            dst[1] = ((src[1] as u32 * a + 16 * inv + 127) / 255) as u8;
                            dst[2] = ((src[2] as u32 * a + 22 * inv + 127) / 255) as u8;
                        }
                    });
                (w, h, rgb)
            }
            other => {
                let buf = other.to_rgb8();
                let (w, h) = buf.dimensions();
                (w, h, buf.into_raw())
            }
        };

        if src_w == 0 || src_h == 0 {
            return Self {
                width: 0,
                height: 0,
                rgb: Arc::new(Vec::new()),
            };
        }

        // Preserve full sharpness for Zoom (largest required scale across both axes),
        // while immediately shedding excess megapixels (e.g. 16320x9180 -> 3200x1800).
        let cap_w = max_w.max(1) as f64;
        let cap_h = max_h.max(1) as f64;
        let cap_scale = (cap_w / src_w as f64).max(cap_h / src_h as f64);

        if cap_scale < 0.99 {
            let capped_w = ((src_w as f64 * cap_scale).round() as u32).max(1);
            let capped_h = ((src_h as f64 * cap_scale).round() as u32).max(1);
            let resized = resize_rgb_parallel(&raw_rgb, src_w, src_h, capped_w, capped_h);
            drop(raw_rgb);
            trim_glibc_heap();
            Self {
                width: capped_w,
                height: capped_h,
                rgb: Arc::new(resized),
            }
        } else {
            Self {
                width: src_w,
                height: src_h,
                rgb: Arc::new(raw_rgb),
            }
        }
    }

    /// Scales and crops the image in a single parallel Rayon pass directly into a Wayland
    /// `Xrgb8888` (`[B, G, R, 255]`) byte buffer of exact size `target_w * target_h * 4`,
    /// applying the brightness LUT inline with zero intermediate RGBA allocations.
    pub fn scale_to_xrgb8888(
        &self,
        target_w: u32,
        target_h: u32,
        mode: ScalingMode,
        brightness: i32,
    ) -> Vec<u8> {
        let target_w = target_w.max(1);
        let target_h = target_h.max(1);
        let byte_len = (target_w as usize) * (target_h as usize) * 4;

        if self.width == 0
            || self.height == 0
            || self.rgb.len() < (self.width as usize) * (self.height as usize) * 3
        {
            return vec![0u8; byte_len];
        }

        let (crop_x, crop_y, crop_w, crop_h, dst_x, dst_y, dst_w, dst_h, needs_letterbox) =
            match mode {
                ScalingMode::Stretch => (
                    0u32,
                    0u32,
                    self.width,
                    self.height,
                    0u32,
                    0u32,
                    target_w,
                    target_h,
                    false,
                ),
                ScalingMode::Zoom => {
                    let (cx, cy, cw, ch) = if (self.width as u64) * (target_h as u64)
                        > (target_w as u64) * (self.height as u64)
                    {
                        let ch = self.height;
                        let cw = ((self.height as f64 * target_w as f64 / target_h as f64).round()
                            as u32)
                            .clamp(1, self.width);
                        ((self.width - cw) / 2, 0, cw, ch)
                    } else {
                        let cw = self.width;
                        let ch = ((self.width as f64 * target_h as f64 / target_w as f64).round()
                            as u32)
                            .clamp(1, self.height);
                        (0, (self.height - ch) / 2, cw, ch)
                    };
                    (cx, cy, cw, ch, 0, 0, target_w, target_h, false)
                }
                ScalingMode::Fit => {
                    let scale = (target_w as f64 / self.width as f64)
                        .min(target_h as f64 / self.height as f64);
                    let dw = ((self.width as f64 * scale).round() as u32).clamp(1, target_w);
                    let dh = ((self.height as f64 * scale).round() as u32).clamp(1, target_h);
                    let dx = (target_w - dw) / 2;
                    let dy = (target_h - dh) / 2;
                    (
                        0,
                        0,
                        self.width,
                        self.height,
                        dx,
                        dy,
                        dw,
                        dh,
                        dw < target_w || dh < target_h,
                    )
                }
            };

        let lut = create_brightness_lut(brightness);
        let mut xrgb = vec![0u8; byte_len];

        if needs_letterbox {
            // Letterbox background: RGB(14, 16, 22) -> XRGB8888 [22, 16, 14, 255]
            xrgb.par_chunks_exact_mut(4).for_each(|px| {
                px[0] = 22;
                px[1] = 16;
                px[2] = 14;
                px[3] = 255;
            });
        }

        let src = self.rgb.as_slice();
        let src_stride = (self.width as usize) * 3;
        let dst_stride = (target_w as usize) * 4;
        let cx = crop_x as usize;
        let cy = crop_y as usize;
        let cw = crop_w as usize;
        let ch = crop_h as usize;
        let dx0 = dst_x as usize;
        let dy0 = dst_y as usize;
        let dw = dst_w as usize;
        let dh = dst_h as usize;

        let active_rows = &mut xrgb[dy0 * dst_stride..(dy0 + dh) * dst_stride];

        if cw == dw && ch == dh {
            // Fast 1:1 direct copy + brightness LUT (common path after load_for_max_dims!)
            active_rows
                .par_chunks_exact_mut(dst_stride)
                .enumerate()
                .for_each(|(row_idx, dst_row)| {
                    let src_row = &src[(cy + row_idx) * src_stride + cx * 3
                        ..(cy + row_idx) * src_stride + (cx + dw) * 3];
                    let dst_slice = &mut dst_row[dx0 * 4..(dx0 + dw) * 4];
                    for (d, s) in dst_slice.chunks_exact_mut(4).zip(src_row.chunks_exact(3)) {
                        d[0] = lut[s[2] as usize];
                        d[1] = lut[s[1] as usize];
                        d[2] = lut[s[0] as usize];
                        d[3] = 255;
                    }
                });
        } else if cw > dw * 2 || ch > dh * 2 {
            // Box/area downscale + brightness LUT + XRGB8888 in one pass
            let x_bounds: Vec<(usize, usize)> = (0..dw)
                .map(|dx| {
                    let x0 = cx + (dx * cw) / dw;
                    let x1 = (cx + ((dx + 1) * cw) / dw).max(x0 + 1).min(cx + cw);
                    (x0, x1)
                })
                .collect();

            active_rows
                .par_chunks_exact_mut(dst_stride)
                .enumerate()
                .for_each(|(row_idx, dst_row)| {
                    let y0 = cy + (row_idx * ch) / dh;
                    let y1 = (cy + ((row_idx + 1) * ch) / dh).max(y0 + 1).min(cy + ch);
                    let y_count = y1 - y0;
                    let dst_slice = &mut dst_row[dx0 * 4..(dx0 + dw) * 4];

                    for (dx, &(x0, x1)) in x_bounds.iter().enumerate() {
                        let count = (y_count * (x1 - x0)) as u32;
                        let half = count >> 1;
                        let mut r_sum = 0u32;
                        let mut g_sum = 0u32;
                        let mut b_sum = 0u32;

                        for sy in y0..y1 {
                            let row_off = sy * src_stride;
                            for sx in x0..x1 {
                                let idx = row_off + sx * 3;
                                r_sum += src[idx] as u32;
                                g_sum += src[idx + 1] as u32;
                                b_sum += src[idx + 2] as u32;
                            }
                        }

                        let out = dx * 4;
                        dst_slice[out] = lut[((b_sum + half) / count) as usize];
                        dst_slice[out + 1] = lut[((g_sum + half) / count) as usize];
                        dst_slice[out + 2] = lut[((r_sum + half) / count) as usize];
                        dst_slice[out + 3] = 255;
                    }
                });
        } else {
            // Fixed-point bilinear + brightness LUT + XRGB8888 in one pass
            let max_sx = cx + cw - 1;
            let max_sy = cy + ch - 1;
            let x_map: Vec<(usize, usize, u32)> = (0..dw)
                .map(|dx| {
                    let fx = ((dx as f64 + 0.5) * (cw as f64) / (dw as f64) - 0.5)
                        .clamp(0.0, (cw - 1) as f64);
                    let x0 = cx + fx.floor() as usize;
                    let x1 = (x0 + 1).min(max_sx);
                    let wx = ((fx - fx.floor()) * 256.0).round() as u32;
                    (x0 * 3, x1 * 3, wx)
                })
                .collect();

            active_rows
                .par_chunks_exact_mut(dst_stride)
                .enumerate()
                .for_each(|(row_idx, dst_row)| {
                    let fy = ((row_idx as f64 + 0.5) * (ch as f64) / (dh as f64) - 0.5)
                        .clamp(0.0, (ch - 1) as f64);
                    let y0 = cy + fy.floor() as usize;
                    let y1 = (y0 + 1).min(max_sy);
                    let wy = ((fy - fy.floor()) * 256.0).round() as u32;
                    let inv_wy = 256 - wy;

                    let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
                    let row1 = &src[y1 * src_stride..(y1 + 1) * src_stride];
                    let dst_slice = &mut dst_row[dx0 * 4..(dx0 + dw) * 4];

                    for (dx, &(x0, x1, wx)) in x_map.iter().enumerate() {
                        let inv_wx = 256 - wx;
                        let w00 = inv_wx * inv_wy;
                        let w10 = wx * inv_wy;
                        let w01 = inv_wx * wy;
                        let w11 = wx * wy;

                        let r = (row0[x0] as u32 * w00
                            + row0[x1] as u32 * w10
                            + row1[x0] as u32 * w01
                            + row1[x1] as u32 * w11
                            + 32768)
                            >> 16;
                        let g = (row0[x0 + 1] as u32 * w00
                            + row0[x1 + 1] as u32 * w10
                            + row1[x0 + 1] as u32 * w01
                            + row1[x1 + 1] as u32 * w11
                            + 32768)
                            >> 16;
                        let b = (row0[x0 + 2] as u32 * w00
                            + row0[x1 + 2] as u32 * w10
                            + row1[x0 + 2] as u32 * w01
                            + row1[x1 + 2] as u32 * w11
                            + 32768)
                            >> 16;

                        let out = dx * 4;
                        dst_slice[out] = lut[b as usize];
                        dst_slice[out + 1] = lut[g as usize];
                        dst_slice[out + 2] = lut[r as usize];
                        dst_slice[out + 3] = 255;
                    }
                });
        }

        xrgb
    }
}

/// Fast parallel SIMD-friendly fixed-point crossfade between two `Xrgb8888` buffers
/// (used as a fallback on compositors without `wp_alpha_modifier_v1`).
pub fn blend_xrgb8888(from: &[u8], to: &[u8], dst: &mut [u8], progress: f32) {
    let t = progress.clamp(0.0, 1.0);
    // Cubic smoothstep easing: 3t^2 - 2t^3
    let eased = t * t * (3.0 - 2.0 * t);
    let alpha = (eased * 256.0).round() as u32;
    let inv_alpha = 256u32.saturating_sub(alpha);

    if alpha == 0 {
        dst.copy_from_slice(from);
        return;
    }
    if alpha >= 256 {
        dst.copy_from_slice(to);
        return;
    }

    dst.par_chunks_exact_mut(4)
        .zip(from.par_chunks_exact(4).zip(to.par_chunks_exact(4)))
        .for_each(|(d, (f, t_px))| {
            d[0] = (((f[0] as u32 * inv_alpha) + (t_px[0] as u32 * alpha)) >> 8) as u8;
            d[1] = (((f[1] as u32 * inv_alpha) + (t_px[1] as u32 * alpha)) >> 8) as u8;
            d[2] = (((f[2] as u32 * inv_alpha) + (t_px[2] as u32 * alpha)) >> 8) as u8;
            d[3] = 255;
        });
}

/// Fast parallel radial center-expanding fade between two `Xrgb8888` buffers.
///
/// The new image fades in softly at the center of the screen and expands outward
/// with a wide quintic-feathered gradient until every corner reaches 100% opacity.
/// Pixels strictly outside the outer radius or inside the inner opaque radius use
/// direct `copy_from_slice` (`memcpy`) for 120 Hz HiDPI smoothness.
pub fn blend_center_expand_xrgb8888(
    from: &[u8],
    to: &[u8],
    dst: &mut [u8],
    width: u32,
    height: u32,
    progress: f32,
) {
    let t = progress.clamp(0.0, 1.0);
    if t <= 0.0 || width == 0 || height == 0 {
        dst.copy_from_slice(from);
        return;
    }
    if t >= 1.0 {
        dst.copy_from_slice(to);
        return;
    }

    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    if from.len() < row_bytes * h || to.len() < row_bytes * h || dst.len() < row_bytes * h {
        return;
    }

    // Cubic smoothstep for the radial sweep so center emergence begins immediately with
    // zero velocity at start and finish; spatial feather uses quintic smootherstep.
    let eased = t * t * (3.0 - 2.0 * t);

    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let max_radius = (cx * cx + cy * cy).sqrt() + 0.5;
    let feather = (max_radius * 0.45).max(1.0);
    let inv_feather = 1.0 / feather;

    let r_outer = eased * (max_radius + feather);
    let r_inner = r_outer - feather;
    let r_outer_sq = r_outer * r_outer;
    let r_inner_sq = if r_inner > 0.0 {
        r_inner * r_inner
    } else {
        -1.0
    };

    let blend_span = |dst_row: &mut [u8],
                      from_row: &[u8],
                      to_row: &[u8],
                      x_start: usize,
                      x_end: usize,
                      dy2: f32| {
        for x in x_start..x_end {
            let dx = (x as f32 + 0.5) - cx;
            let r = (dx * dx + dy2).sqrt();
            let u = ((r_outer - r) * inv_feather).clamp(0.0, 1.0);
            let alpha = (smootherstep(u) * 256.0).round() as u32;
            let inv_alpha = 256u32.saturating_sub(alpha);
            let off = x * 4;
            dst_row[off] =
                (((from_row[off] as u32 * inv_alpha) + (to_row[off] as u32 * alpha)) >> 8) as u8;
            dst_row[off + 1] = (((from_row[off + 1] as u32 * inv_alpha)
                + (to_row[off + 1] as u32 * alpha))
                >> 8) as u8;
            dst_row[off + 2] = (((from_row[off + 2] as u32 * inv_alpha)
                + (to_row[off + 2] as u32 * alpha))
                >> 8) as u8;
            dst_row[off + 3] = 255;
        }
    };

    dst[..row_bytes * h]
        .par_chunks_exact_mut(row_bytes)
        .enumerate()
        .for_each(|(y, dst_row)| {
            let row_off = y * row_bytes;
            let from_row = &from[row_off..row_off + row_bytes];
            let to_row = &to[row_off..row_off + row_bytes];

            let dy = (y as f32 + 0.5) - cy;
            let dy2 = dy * dy;

            if dy2 >= r_outer_sq {
                dst_row.copy_from_slice(from_row);
                return;
            }

            let outer_dx = (r_outer_sq - dy2).sqrt();
            let outer_l = ((cx - outer_dx - 0.5).floor().max(0.0) as usize).min(w);
            let outer_r = ((cx + outer_dx + 0.5).ceil().max(0.0) as usize).min(w);

            if outer_l > 0 {
                dst_row[..outer_l * 4].copy_from_slice(&from_row[..outer_l * 4]);
            }
            if outer_r < w {
                dst_row[outer_r * 4..].copy_from_slice(&from_row[outer_r * 4..]);
            }

            if r_inner > 0.0 && dy2 < r_inner_sq {
                let inner_dx = (r_inner_sq - dy2).sqrt();
                let inner_l =
                    ((cx - inner_dx + 0.5).ceil().max(0.0) as usize).clamp(outer_l, outer_r);
                let inner_r =
                    ((cx + inner_dx - 0.5).floor().max(0.0) as usize).clamp(inner_l, outer_r);

                if inner_l > outer_l {
                    blend_span(dst_row, from_row, to_row, outer_l, inner_l, dy2);
                }
                if inner_r > inner_l {
                    dst_row[inner_l * 4..inner_r * 4]
                        .copy_from_slice(&to_row[inner_l * 4..inner_r * 4]);
                }
                if outer_r > inner_r {
                    blend_span(dst_row, from_row, to_row, inner_r, outer_r, dy2);
                }
            } else if outer_r > outer_l {
                blend_span(dst_row, from_row, to_row, outer_l, outer_r, dy2);
            }
        });
}

/// Fast parallel soft directional wipe (left -> right) between two `Xrgb8888` buffers.
///
/// Precomputes the horizontal quintic-feathered alpha strip once per frame (fits in L1 cache)
/// and uses direct `copy_from_slice` (`memcpy`) outside the feathered band for effortless 120 Hz.
pub fn blend_soft_wipe_xrgb8888(
    from: &[u8],
    to: &[u8],
    dst: &mut [u8],
    width: u32,
    height: u32,
    progress: f32,
) {
    let t = progress.clamp(0.0, 1.0);
    if t <= 0.0 || width == 0 || height == 0 {
        dst.copy_from_slice(from);
        return;
    }
    if t >= 1.0 {
        dst.copy_from_slice(to);
        return;
    }

    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    if from.len() < row_bytes * h || to.len() < row_bytes * h || dst.len() < row_bytes * h {
        return;
    }

    let eased = t * t * (3.0 - 2.0 * t);
    let wf = w as f32;
    let feather = (wf * 0.40).max(1.0);
    let inv_feather = 1.0 / feather;

    let x_front = eased * (wf + feather);
    let x_back = x_front - feather;

    let blend_start = ((x_back - 0.5).floor().max(0.0) as usize).min(w);
    let blend_end = ((x_front + 0.5).ceil().max(0.0) as usize)
        .min(w)
        .max(blend_start);

    let alphas: Vec<u32> = (blend_start..blend_end)
        .map(|x| {
            let u = ((x_front - (x as f32 + 0.5)) * inv_feather).clamp(0.0, 1.0);
            (smootherstep(u) * 256.0).round() as u32
        })
        .collect();

    dst[..row_bytes * h]
        .par_chunks_exact_mut(row_bytes)
        .enumerate()
        .for_each(|(y, dst_row)| {
            let row_off = y * row_bytes;
            let from_row = &from[row_off..row_off + row_bytes];
            let to_row = &to[row_off..row_off + row_bytes];

            if blend_start > 0 {
                dst_row[..blend_start * 4].copy_from_slice(&to_row[..blend_start * 4]);
            }
            for (i, &alpha) in alphas.iter().enumerate() {
                let inv_alpha = 256u32.saturating_sub(alpha);
                let off = (blend_start + i) * 4;
                dst_row[off] = (((from_row[off] as u32 * inv_alpha)
                    + (to_row[off] as u32 * alpha))
                    >> 8) as u8;
                dst_row[off + 1] = (((from_row[off + 1] as u32 * inv_alpha)
                    + (to_row[off + 1] as u32 * alpha))
                    >> 8) as u8;
                dst_row[off + 2] = (((from_row[off + 2] as u32 * inv_alpha)
                    + (to_row[off + 2] as u32 * alpha))
                    >> 8) as u8;
                dst_row[off + 3] = 255;
            }
            if blend_end < w {
                dst_row[blend_end * 4..].copy_from_slice(&from_row[blend_end * 4..]);
            }
        });
}

struct CachedOutputBuffer {
    phys_w: u32,
    phys_h: u32,
    scaling_mode: ScalingMode,
    brightness: i32,
    xrgb: Vec<u8>,
}

struct HwFadeSubsurface {
    wl_surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    viewport: Option<wp_viewport::WpViewport>,
    alpha: wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1,
    _buffer: Buffer,
}

impl Drop for HwFadeSubsurface {
    fn drop(&mut self) {
        self.alpha.destroy();
        if let Some(vp) = &self.viewport {
            vp.destroy();
        }
        self.subsurface.destroy();
        self.wl_surface.destroy();
    }
}

struct OutputSurface {
    output: wl_output::WlOutput,
    layer_surface: LayerSurface,
    base_viewport: Option<wp_viewport::WpViewport>,
    fractional_scale_obj: Option<wp_fractional_scale_v1::WpFractionalScaleV1>,
    pool: Option<SlotPool>,
    logical_w: u32,
    logical_h: u32,
    fractional_scale: Option<u32>,
    fallback_scale: u32,
    phys_w: u32,
    phys_h: u32,
    configured: bool,
    base_buffer: Option<Buffer>,
    hw_sub: Option<HwFadeSubsurface>,
    from_pixels: Vec<u8>,
    to_pixels: Vec<u8>,
    last_commit: Instant,
    done: bool,
}

impl Drop for OutputSurface {
    fn drop(&mut self) {
        // Destroy subsurface & protocol objects cleanly before parent LayerSurface drops
        self.hw_sub = None;
        if let Some(vp) = self.base_viewport.take() {
            vp.destroy();
        }
        if let Some(fs_obj) = self.fractional_scale_obj.take() {
            fs_obj.destroy();
        }
        self.base_buffer = None;
    }
}

impl OutputSurface {
    fn compute_physical_size(&mut self, use_viewporter: bool) -> (u32, u32) {
        if use_viewporter {
            let scale_120 = self.fractional_scale.unwrap_or(self.fallback_scale * 120);
            self.phys_w = ((self.logical_w * scale_120) / 120).max(1);
            self.phys_h = ((self.logical_h * scale_120) / 120).max(1);
        } else {
            self.phys_w = self.logical_w.max(1);
            self.phys_h = self.logical_h.max(1);
        }
        (self.phys_w, self.phys_h)
    }

    fn anim_surface(&self) -> &wl_surface::WlSurface {
        if let Some(sub) = &self.hw_sub {
            &sub.wl_surface
        } else {
            self.layer_surface.wl_surface()
        }
    }

    fn draw_cpu_frame(
        &mut self,
        blend_progress: f32,
        fade_style: FadeStyle,
        qh: Option<&QueueHandle<WaylandLayerState>>,
    ) -> Result<()> {
        if !self.configured || self.phys_w == 0 || self.phys_h == 0 {
            return Ok(());
        }
        let stride = self.phys_w as i32 * 4;
        let byte_len = (self.phys_w as usize) * (self.phys_h as usize) * 4;
        if self.to_pixels.len() != byte_len {
            return Ok(());
        }
        let Some(pool) = self.pool.as_mut() else {
            return Ok(());
        };

        let (buffer, canvas) = pool
            .create_buffer(
                self.phys_w as i32,
                self.phys_h as i32,
                stride,
                wl_shm::Format::Xrgb8888,
            )
            .context("Failed to allocate SHM buffer")?;

        if self.from_pixels.len() == byte_len {
            match fade_style {
                FadeStyle::Crossfade | FadeStyle::Random => blend_xrgb8888(
                    &self.from_pixels,
                    &self.to_pixels,
                    &mut canvas[..byte_len],
                    blend_progress,
                ),
                FadeStyle::CenterExpand => blend_center_expand_xrgb8888(
                    &self.from_pixels,
                    &self.to_pixels,
                    &mut canvas[..byte_len],
                    self.phys_w,
                    self.phys_h,
                    blend_progress,
                ),
                FadeStyle::SoftWipe => blend_soft_wipe_xrgb8888(
                    &self.from_pixels,
                    &self.to_pixels,
                    &mut canvas[..byte_len],
                    self.phys_w,
                    self.phys_h,
                    blend_progress,
                ),
            }
        } else {
            canvas[..byte_len].copy_from_slice(&self.to_pixels);
        }

        let wl_surf = self.layer_surface.wl_surface();
        if let Some(vp) = &self.base_viewport {
            vp.set_destination(self.logical_w as i32, self.logical_h as i32);
        }
        buffer
            .attach_to(wl_surf)
            .context("Failed to attach SHM buffer to layer surface")?;
        wl_surf.damage_buffer(0, 0, self.phys_w as i32, self.phys_h as i32);
        if let Some(qh) = qh {
            wl_surf.frame(qh, wl_surf.clone());
        }
        wl_surf.commit();
        self.last_commit = Instant::now();
        Ok(())
    }

    fn set_hw_alpha(&mut self, progress: f32, qh: Option<&QueueHandle<WaylandLayerState>>) {
        let Some(sub) = &self.hw_sub else {
            return;
        };
        let eased = smootherstep(progress);
        sub.alpha.set_multiplier(alpha_multiplier(eased));
        sub.wl_surface
            .damage_buffer(0, 0, self.phys_w as i32, self.phys_h as i32);
        if let Some(qh) = qh {
            sub.wl_surface.frame(qh, sub.wl_surface.clone());
        }
        sub.wl_surface.commit();
        self.last_commit = Instant::now();
    }
}

struct ActiveFade {
    start: Instant,
    duration: Duration,
    hw_mode: bool,
    fade_style: FadeStyle,
}

pub struct WaylandLayerState {
    registry_state: RegistryState,
    compositor_state: CompositorState,
    output_state: OutputState,
    shm_state: Shm,
    layer_shell: LayerShell,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    alpha_modifier: Option<wp_alpha_modifier_v1::WpAlphaModifierV1>,
    viewporter: Option<wp_viewporter::WpViewporter>,
    fractional_scale_manager: Option<wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1>,
    surfaces: HashMap<u32, OutputSurface>,
    known_output_dims: HashMap<u32, (u32, u32)>,
    cached_from_buffers: HashMap<u32, CachedOutputBuffer>,
    from_wallpaper: Option<DecodedWallpaper>,
    from_brightness: i32,
    scaling_mode: ScalingMode,
    active_fade: Option<ActiveFade>,
}

impl WaylandLayerState {
    fn has_hw_fade(&self) -> bool {
        self.alpha_modifier.is_some() && self.subcompositor.is_some()
    }

    fn max_output_dims(&self) -> (u32, u32) {
        let mut max_w = 1920u32;
        let mut max_h = 1080u32;

        for &(w, h) in self.known_output_dims.values() {
            max_w = max_w.max(w);
            max_h = max_h.max(h);
        }

        for output in self.output_state.outputs() {
            if let Some(info) = self.output_state.info(&output) {
                let mut found_current_mode = false;
                for mode in &info.modes {
                    if mode.current {
                        let (mw, mh) = match info.transform {
                            wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270 => (mode.dimensions.1, mode.dimensions.0),
                            _ => (mode.dimensions.0, mode.dimensions.1),
                        };
                        max_w = max_w.max(mw.max(1) as u32);
                        max_h = max_h.max(mh.max(1) as u32);
                        found_current_mode = true;
                    }
                }
                // Only fall back to `logical_size * integer scale_factor` when no current mode
                // is advertised, because integer scale overshoots fractional-scaled displays
                // (e.g. 175% scale rounds up to 2x: 1646x1029 * 2 = 3292x2058 vs real 2880x1800).
                if !found_current_mode {
                    if let Some((lw, lh)) = info.logical_size {
                        let s = info.scale_factor.max(1) as u32;
                        max_w = max_w.max((lw.max(1) as u32) * s);
                        max_h = max_h.max((lh.max(1) as u32) * s);
                    }
                }
            }
        }

        (max_w, max_h)
    }

    fn create_surface_for_output(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let Some(info) = self.output_state.info(&output) else {
            return;
        };
        let id = info.id;
        if self.surfaces.contains_key(&id) {
            return;
        }
        let fallback_scale = info.scale_factor.max(1) as u32;

        let surface = self.compositor_state.create_surface(qh);
        // Empty input region so mouse clicks/scrolls pass straight through
        if let Ok(region) = smithay_client_toolkit::compositor::Region::new(&self.compositor_state)
        {
            surface.set_input_region(Some(region.wl_region()));
        }

        let base_viewport = self
            .viewporter
            .as_ref()
            .map(|vp| vp.get_viewport(&surface, qh, ()));
        let fractional_scale_obj = self
            .fractional_scale_manager
            .as_ref()
            .map(|fs| fs.get_fractional_scale(&surface, qh, id));

        let layer_surface = self.layer_shell.create_layer_surface(
            qh,
            surface,
            Layer::Bottom,
            Some("cachyos-wallpaper-crossfade"),
            Some(&output),
        );
        layer_surface.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer_surface.set_exclusive_zone(-1);
        layer_surface.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer_surface.set_size(0, 0);
        layer_surface.commit();

        self.surfaces.insert(
            id,
            OutputSurface {
                output,
                layer_surface,
                base_viewport,
                fractional_scale_obj,
                pool: None,
                logical_w: 0,
                logical_h: 0,
                fractional_scale: None,
                fallback_scale,
                phys_w: 0,
                phys_h: 0,
                configured: false,
                base_buffer: None,
                hw_sub: None,
                from_pixels: Vec::new(),
                to_pixels: Vec::new(),
                last_commit: Instant::now(),
                done: false,
            },
        );
    }

    fn spawn_all_output_surfaces(&mut self, qh: &QueueHandle<Self>) {
        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            self.create_surface_for_output(qh, output);
        }
    }

    fn destroy_all_output_surfaces(&mut self) {
        self.active_fade = None;
        self.surfaces.clear();
    }

    fn mount_initial_frames(
        &mut self,
        qh: &QueueHandle<Self>,
        from_wp: &DecodedWallpaper,
        from_brightness: i32,
        to_wp: &DecodedWallpaper,
        to_brightness: i32,
        mode: ScalingMode,
        fade_style: FadeStyle,
    ) -> Result<()> {
        let use_viewporter = self.viewporter.is_some();
        let hw_mode = fade_style == FadeStyle::Crossfade && self.has_hw_fade();

        let output_ids: Vec<u32> = self.surfaces.keys().copied().collect();
        for id in output_ids {
            let Some(surf) = self.surfaces.get_mut(&id) else {
                continue;
            };
            if !surf.configured || surf.logical_w == 0 || surf.logical_h == 0 {
                continue;
            }
            let (phys_w, phys_h) = surf.compute_physical_size(use_viewporter);
            self.known_output_dims.insert(id, (phys_w, phys_h));

            let byte_len = (phys_w as usize) * (phys_h as usize) * 4;
            let stride = phys_w as i32 * 4;

            // Reuse cached `from` buffer from previous transition when dimensions/mode/brightness match (0ms!)
            let from_xrgb = match self.cached_from_buffers.remove(&id) {
                Some(cached)
                    if cached.phys_w == phys_w
                        && cached.phys_h == phys_h
                        && cached.scaling_mode == mode
                        && cached.brightness == from_brightness
                        && cached.xrgb.len() == byte_len =>
                {
                    cached.xrgb
                }
                _ => from_wp.scale_to_xrgb8888(phys_w, phys_h, mode, from_brightness),
            };

            let to_xrgb = to_wp.scale_to_xrgb8888(phys_w, phys_h, mode, to_brightness);

            // 2 static buffers for HW fade, or triple-buffered pool for 120 Hz CPU/radial fade
            let pool_slots = if hw_mode { 2 } else { 3 };
            let mut pool = SlotPool::new(byte_len * pool_slots, &self.shm_state)
                .context("Failed to create Wayland SHM pool")?;

            if hw_mode {
                let (base_buf, base_canvas) = pool
                    .create_buffer(
                        phys_w as i32,
                        phys_h as i32,
                        stride,
                        wl_shm::Format::Xrgb8888,
                    )
                    .context("Failed to allocate base SHM buffer")?;
                base_canvas[..byte_len].copy_from_slice(&from_xrgb);

                let (sub_buf, sub_canvas) = pool
                    .create_buffer(
                        phys_w as i32,
                        phys_h as i32,
                        stride,
                        wl_shm::Format::Xrgb8888,
                    )
                    .context("Failed to allocate subsurface SHM buffer")?;
                sub_canvas[..byte_len].copy_from_slice(&to_xrgb);

                let base_wl = surf.layer_surface.wl_surface();
                if let Some(vp) = &surf.base_viewport {
                    vp.set_destination(surf.logical_w as i32, surf.logical_h as i32);
                }
                base_buf
                    .attach_to(base_wl)
                    .context("Failed to attach base SHM buffer")?;
                base_wl.damage_buffer(0, 0, phys_w as i32, phys_h as i32);

                // Create hardware-composited fading subsurface above the opaque base layer
                let sub_wl = self.compositor_state.create_surface(qh);
                if let Ok(region) =
                    smithay_client_toolkit::compositor::Region::new(&self.compositor_state)
                {
                    sub_wl.set_input_region(Some(region.wl_region()));
                }
                let subcompositor = self.subcompositor.as_ref().unwrap();
                let subsurface = subcompositor.get_subsurface(&sub_wl, base_wl, qh, ());
                subsurface.set_desync();
                subsurface.set_position(0, 0);
                subsurface.place_above(base_wl);

                let sub_vp = self
                    .viewporter
                    .as_ref()
                    .map(|vp| vp.get_viewport(&sub_wl, qh, ()));
                if let Some(vp) = &sub_vp {
                    vp.set_destination(surf.logical_w as i32, surf.logical_h as i32);
                }

                let alpha = self
                    .alpha_modifier
                    .as_ref()
                    .unwrap()
                    .get_surface(&sub_wl, qh, ());
                alpha.set_multiplier(0);

                sub_buf
                    .attach_to(&sub_wl)
                    .context("Failed to attach subsurface SHM buffer")?;
                sub_wl.damage_buffer(0, 0, phys_w as i32, phys_h as i32);
                sub_wl.commit();

                // Commit parent after subsurface so both latch atomically on frame 0.0
                base_wl.commit();

                surf.pool = Some(pool);
                surf.base_buffer = Some(base_buf);
                surf.hw_sub = Some(HwFadeSubsurface {
                    wl_surface: sub_wl,
                    subsurface,
                    viewport: sub_vp,
                    alpha,
                    _buffer: sub_buf,
                });
                // Keep `to_pixels` to populate `cached_from_buffers` for the next transition
                surf.to_pixels = to_xrgb;
                surf.last_commit = Instant::now();
            } else {
                surf.pool = Some(pool);
                surf.from_pixels = from_xrgb;
                surf.to_pixels = to_xrgb;
                let _ = surf.draw_cpu_frame(0.0, fade_style, None);
            }
        }

        Ok(())
    }

    fn arm_initial_frame_callbacks(&mut self, qh: &QueueHandle<Self>) {
        for surf in self.surfaces.values_mut() {
            if !surf.configured || surf.phys_w == 0 || surf.phys_h == 0 {
                continue;
            }
            let anim_wl = surf.anim_surface().clone();
            anim_wl.frame(qh, anim_wl.clone());
            anim_wl.commit();
            surf.last_commit = Instant::now();
        }
    }
}

impl CompositorHandler for WaylandLayerState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        let Some(anim) = &self.active_fade else {
            return;
        };
        let elapsed = anim.start.elapsed();
        let progress = (elapsed.as_secs_f32() / anim.duration.as_secs_f32()).clamp(0.0, 1.0);
        let done = progress >= 1.0;
        let hw_mode = anim.hw_mode;
        let fade_style = anim.fade_style;
        let next_qh = if done { None } else { Some(qh) };

        for surf in self.surfaces.values_mut() {
            if surf.anim_surface() == surface {
                if hw_mode {
                    surf.set_hw_alpha(progress, next_qh);
                } else {
                    let _ = surf.draw_cpu_frame(progress, fade_style, next_qh);
                }
                surf.done = done;
                break;
            }
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandLayerState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let dead_ids: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|(_, s)| s.output == output)
            .map(|(&id, _)| id)
            .collect();
        for id in dead_ids {
            self.surfaces.remove(&id);
            self.known_output_dims.remove(&id);
            self.cached_from_buffers.remove(&id);
        }
    }
}

impl LayerShellHandler for WaylandLayerState {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, layer: &LayerSurface) {
        self.surfaces.retain(|_, s| &s.layer_surface != layer);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let new_w = configure.new_size.0.max(1);
        let new_h = configure.new_size.1.max(1);

        for surf in self.surfaces.values_mut() {
            if &surf.layer_surface == layer {
                surf.logical_w = new_w;
                surf.logical_h = new_h;
                surf.configured = true;
                break;
            }
        }
    }
}

impl ShmHandler for WaylandLayerState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm_state
    }
}

impl ProvidesRegistryState for WaylandLayerState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState];
}

impl Dispatch<wp_fractional_scale_v1::WpFractionalScaleV1, u32> for WaylandLayerState {
    fn event(
        state: &mut Self,
        _proxy: &wp_fractional_scale_v1::WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        output_id: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if let Some(surf) = state.surfaces.get_mut(output_id) {
                surf.fractional_scale = Some(scale.max(120));
            }
        }
    }
}

delegate_noop!(WaylandLayerState: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(WaylandLayerState: ignore wl_subsurface::WlSubsurface);
delegate_noop!(WaylandLayerState: ignore wp_alpha_modifier_v1::WpAlphaModifierV1);
delegate_noop!(WaylandLayerState: ignore wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1);
delegate_noop!(WaylandLayerState: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandLayerState: ignore wp_viewport::WpViewport);
delegate_noop!(WaylandLayerState: ignore wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1);

delegate_compositor!(WaylandLayerState);
delegate_output!(WaylandLayerState);
delegate_shm!(WaylandLayerState);
delegate_layer!(WaylandLayerState);
delegate_registry!(WaylandLayerState);

struct CosmicSyncRequest {
    original_path: PathBuf,
    wallpaper: DecodedWallpaper,
    brightness: i32,
    scaling_mode: ScalingMode,
    reply: mpsc::Sender<(PathBuf, bool)>,
}

/// Single persistent worker thread for background brightness-PNG encoding and COSMIC config sync.
/// Reusing one thread avoids per-transition glibc malloc arena proliferation.
struct CosmicSyncWorker {
    tx: mpsc::Sender<CosmicSyncRequest>,
}

impl CosmicSyncWorker {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel::<CosmicSyncRequest>();
        let _ = std::thread::Builder::new()
            .name("cosmic-sync".to_string())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    let cosmic_path = resolve_cosmic_path_fast(
                        &req.original_path,
                        &req.wallpaper,
                        req.brightness,
                    );
                    let changed = sync_cosmic_background_file(&cosmic_path, req.scaling_mode);
                    let _ = req.reply.send((cosmic_path, changed));
                    trim_glibc_heap();
                }
            });
        Self { tx }
    }

    fn submit(
        &self,
        original_path: PathBuf,
        wallpaper: DecodedWallpaper,
        brightness: i32,
        scaling_mode: ScalingMode,
    ) -> mpsc::Receiver<(PathBuf, bool)> {
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(CosmicSyncRequest {
            original_path,
            wallpaper,
            brightness,
            scaling_mode,
            reply: reply_tx,
        });
        reply_rx
    }
}

pub struct WaylandRenderer {
    conn: Connection,
    event_queue: EventQueue<WaylandLayerState>,
    state: WaylandLayerState,
    cosmic_sync: CosmicSyncWorker,
}

fn connect_wayland_display() -> Result<Connection> {
    if let Ok(conn) = Connection::connect_to_env() {
        return Ok(conn);
    }

    // Fallback for early systemd user autostart when `WAYLAND_DISPLAY` wasn't exported into the
    // service environment yet (e.g. COSMIC uses `wayland-1` in `$XDG_RUNTIME_DIR`).
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let mut candidates: Vec<PathBuf> = fs::read_dir(&runtime_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.starts_with("wayland-") && !n.ends_with(".lock"))
                    .unwrap_or(false)
            })
            .collect();
        candidates.sort();
        for sock_path in candidates {
            if let Ok(stream) = UnixStream::connect(&sock_path) {
                if let Ok(conn) = Connection::from_socket(stream) {
                    return Ok(conn);
                }
            }
        }
    }

    Connection::connect_to_env().context("Failed to connect to Wayland display")
}

impl WaylandRenderer {
    pub fn new(
        initial_scaling: ScalingMode,
        initial_wallpaper: Option<&Path>,
        initial_brightness: i32,
    ) -> Result<Self> {
        let conn = connect_wayland_display()?;
        let (globals, mut event_queue) =
            registry_queue_init(&conn).context("Failed to initialize Wayland registry")?;
        let qh = event_queue.handle();

        let compositor_state =
            CompositorState::bind(&globals, &qh).context("wl_compositor not available")?;
        let shm_state = Shm::bind(&globals, &qh).context("wl_shm not available")?;
        let layer_shell = LayerShell::bind(&globals, &qh)
            .context("zwlr_layer_shell_v1 not supported by compositor")?;
        let output_state = OutputState::new(&globals, &qh);
        let registry_state = RegistryState::new(&globals);

        let subcompositor = globals.bind(&qh, 1..=1, ()).ok();
        let alpha_modifier = globals.bind(&qh, 1..=1, ()).ok();
        let viewporter = globals.bind(&qh, 1..=1, ()).ok();
        let fractional_scale_manager = globals.bind(&qh, 1..=1, ()).ok();

        let mut state = WaylandLayerState {
            registry_state,
            compositor_state,
            output_state,
            shm_state,
            layer_shell,
            subcompositor,
            alpha_modifier,
            viewporter,
            fractional_scale_manager,
            surfaces: HashMap::new(),
            known_output_dims: HashMap::new(),
            cached_from_buffers: HashMap::new(),
            from_wallpaper: None,
            from_brightness: initial_brightness,
            scaling_mode: initial_scaling,
            active_fade: None,
        };

        // Roundtrip to discover outputs & physical resolutions; do NOT create persistent surfaces while idle!
        event_queue.roundtrip(&mut state)?;

        let (max_w, max_h) = state.max_output_dims();
        state.from_wallpaper = initial_wallpaper
            .and_then(|p| DecodedWallpaper::load_for_max_dims(p, max_w, max_h).ok());

        Ok(Self {
            conn,
            event_queue,
            state,
            cosmic_sync: CosmicSyncWorker::new(),
        })
    }

    pub fn max_output_dims(&self) -> (u32, u32) {
        self.state.max_output_dims()
    }

    pub fn backend_info(&self) -> String {
        if self.state.has_hw_fade() {
            "Hardware GPU Crossfade (wp_alpha_modifier + VSync) + COSMIC Hand-off".to_string()
        } else {
            "VSync CPU Crossfade + COSMIC Hand-off (Zero Idle Overlay)".to_string()
        }
    }

    pub fn dispatch_pending(&mut self) -> Result<()> {
        self.event_queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        if let Some(guard) = self.conn.prepare_read() {
            let _ = guard.read();
        }
        self.event_queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    /// Flushes outgoing Wayland requests, waits up to `timeout_ms` for compositor events
    /// (`wl_surface::frame` VSync callbacks and `wl_buffer::release`), reads them, and dispatches.
    fn poll_and_dispatch(&mut self, timeout_ms: i32) -> Result<()> {
        self.event_queue.dispatch_pending(&mut self.state)?;
        self.conn.flush()?;
        let raw_fd = self.conn.as_fd().as_raw_fd();
        if let Some(guard) = self.conn.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: raw_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if ret > 0 && (pfd.revents & libc::POLLIN) != 0 {
                let _ = guard.read();
            }
        }
        self.event_queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }

    /// Performs a silky VSync-locked crossfade on `Layer::Bottom` (GPU-composited via
    /// `wp_alpha_modifier_v1` + `wl_subsurface` at native display refresh rate when available,
    /// or double-buffered CPU fallback otherwise), syncs `cosmic-bg` underneath on a persistent
    /// worker thread so startup latency is zero even for brightness-adjusted images, holds the
    /// 100% frame until `cosmic-bg` finishes committing, and unmaps cleanly.
    ///
    /// Returns the resolved path synced to `cosmic-bg`.
    pub fn transition_to(
        &mut self,
        original_path: &Path,
        wallpaper: DecodedWallpaper,
        brightness: i32,
        scaling_mode: ScalingMode,
        fade_style: FadeStyle,
        fade_duration_secs: f32,
        sync_cosmic: bool,
    ) -> Result<PathBuf> {
        self.dispatch_pending()?;
        self.state.scaling_mode = scaling_mode;
        let fade_style = fade_style.resolve_for_transition();

        let Some(prev_wp) = self.state.from_wallpaper.clone() else {
            let cosmic_path = resolve_cosmic_path_fast(original_path, &wallpaper, brightness);
            if sync_cosmic {
                let _ = sync_cosmic_background_file(&cosmic_path, scaling_mode);
            }
            self.state.from_wallpaper = Some(wallpaper);
            self.state.from_brightness = brightness;
            self.state.cached_from_buffers.clear();
            trim_glibc_heap();
            return Ok(cosmic_path);
        };

        if fade_duration_secs <= 0.05 {
            let cosmic_path = resolve_cosmic_path_fast(original_path, &wallpaper, brightness);
            if sync_cosmic {
                let _ = sync_cosmic_background_file(&cosmic_path, scaling_mode);
            }
            self.state.from_wallpaper = Some(wallpaper);
            self.state.from_brightness = brightness;
            self.state.cached_from_buffers.clear();
            trim_glibc_heap();
            return Ok(cosmic_path);
        }

        // 1. Spawn temporary `Layer::Bottom` surfaces and receive configure + fractional scale
        let qh = self.event_queue.handle();
        self.state.spawn_all_output_surfaces(&qh);
        self.event_queue.roundtrip(&mut self.state)?;

        // 2. Upload frame 0.0 (and static `to` buffer on subsurface for GPU alpha fade)
        let from_brightness = self.state.from_brightness;
        self.state.mount_initial_frames(
            &qh,
            &prev_wp,
            from_brightness,
            &wallpaper,
            brightness,
            scaling_mode,
            fade_style,
        )?;
        // Roundtrip ensures cosmic-comp has latched frame 0.0 on Layer::Bottom before cosmic-bg changes
        self.event_queue.roundtrip(&mut self.state)?;

        // 3. Record `cosmic-bg` state mtime and kick off COSMIC config sync (including any
        //    brightness PNG encoding!) on the persistent worker thread so our crossfade starts immediately.
        let prev_state_mtime = cosmic_bg_state_wallpapers_path()
            .and_then(|p| fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());

        let sync_rx = if sync_cosmic {
            Some(self.cosmic_sync.submit(
                original_path.to_path_buf(),
                wallpaper.clone(),
                brightness,
                scaling_mode,
            ))
        } else {
            None
        };

        // 4. VSync-driven crossfade loop (native 120 Hz / 144 Hz / 60 Hz via wl_surface::frame)
        let duration = Duration::from_secs_f32(fade_duration_secs.clamp(0.5, 10.0));
        let hw_mode = fade_style == FadeStyle::Crossfade && self.state.has_hw_fade();
        let start = Instant::now();
        self.state.active_fade = Some(ActiveFade {
            start,
            duration,
            hw_mode,
            fade_style,
        });
        self.state.arm_initial_frame_callbacks(&qh);
        self.conn.flush()?;

        loop {
            let elapsed = start.elapsed();
            if elapsed >= duration {
                break;
            }
            let remaining_ms = duration.saturating_sub(elapsed).as_millis().clamp(1, 16) as i32;

            self.poll_and_dispatch(remaining_ms)?;

            // Safety fallback: if a compositor/monitor throttled frame callbacks (e.g. initial
            // 0-alpha subsurface or occluded monitor), nudge surfaces after 25ms so fade never stalls.
            let now_elapsed = start.elapsed();
            if now_elapsed < duration {
                let progress = (now_elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
                let mut nudged = false;
                for surf in self.state.surfaces.values_mut() {
                    if !surf.done && surf.last_commit.elapsed() >= Duration::from_millis(25) {
                        if hw_mode {
                            surf.set_hw_alpha(progress, Some(&qh));
                        } else {
                            let _ = surf.draw_cpu_frame(progress, fade_style, Some(&qh));
                        }
                        nudged = true;
                    }
                }
                if nudged {
                    self.conn.flush()?;
                }
            }
        }

        // 5. Commit 100% final frame on all outputs
        self.state.active_fade = None;
        for surf in self.state.surfaces.values_mut() {
            if hw_mode {
                surf.set_hw_alpha(1.0, None);
            } else {
                let _ = surf.draw_cpu_frame(1.0, fade_style, None);
            }
        }
        self.conn.flush()?;
        self.event_queue.roundtrip(&mut self.state)?;

        // 6. Cache the scaled `to` XRGB8888 buffers so the NEXT transition has 0ms `from` setup!
        let mut next_cached = HashMap::new();
        for (&id, surf) in self.state.surfaces.iter_mut() {
            if !surf.to_pixels.is_empty() && surf.phys_w > 0 && surf.phys_h > 0 {
                next_cached.insert(
                    id,
                    CachedOutputBuffer {
                        phys_w: surf.phys_w,
                        phys_h: surf.phys_h,
                        scaling_mode,
                        brightness,
                        xrgb: std::mem::take(&mut surf.to_pixels),
                    },
                );
            }
        }
        self.state.cached_from_buffers = next_cached;

        // 7. Wait for background COSMIC sync + `cosmic-bg` commit on Layer::Background
        let cosmic_path = if let Some(rx) = sync_rx {
            let (resolved_path, cosmic_config_changed) = rx
                .recv()
                .unwrap_or_else(|_| (original_path.to_path_buf(), false));
            wait_for_cosmic_bg_commit(
                &resolved_path,
                prev_state_mtime,
                cosmic_config_changed,
                Duration::from_millis(8000),
            );
            resolved_path
        } else {
            fs::canonicalize(original_path).unwrap_or_else(|_| original_path.to_path_buf())
        };

        // 8. Destroy temporary `Layer::Bottom` surfaces & subsurfaces so `cosmic-bg` owns the static background
        self.state.destroy_all_output_surfaces();
        self.state.from_wallpaper = Some(wallpaper);
        self.state.from_brightness = brightness;
        self.conn.flush()?;
        self.event_queue.roundtrip(&mut self.state)?;
        trim_glibc_heap();

        Ok(cosmic_path)
    }
}

fn resolve_cosmic_path_fast(
    original_path: &Path,
    decoded: &DecodedWallpaper,
    brightness: i32,
) -> PathBuf {
    if brightness == 0 {
        let small_enough = fs::metadata(original_path)
            .map(|m| m.len() <= DIRECT_COSMIC_MAX_BYTES)
            .unwrap_or(false);
        let dims_ok = image::image_dimensions(original_path)
            .map(|(w, h)| {
                w <= decoded.width.saturating_add(64) && h <= decoded.height.saturating_add(64)
            })
            .unwrap_or(false);
        if small_enough && dims_ok {
            return fs::canonicalize(original_path).unwrap_or_else(|_| original_path.to_path_buf());
        }
    }
    match write_brightness_adjusted_rgb_for_cosmic(
        &decoded.rgb,
        decoded.width,
        decoded.height,
        brightness,
    ) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Failed to render cached wallpaper for cosmic: {err:#}");
            fs::canonicalize(original_path).unwrap_or_else(|_| original_path.to_path_buf())
        }
    }
}

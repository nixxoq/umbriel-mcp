use anyhow::{Result, anyhow};
use image::DynamicImage;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_TEMPLATE_DIM: u32 = 1024;
const MIN_TEMPLATE_DIM: u32 = 4;
const MAX_CACHED_DIFF_PIXELS: u64 = 32_000_000;

static HOST_PAUSED_IN_PROCESS: AtomicBool = AtomicBool::new(false);

pub fn host_pause_flag_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(|dir| PathBuf::from(dir).join("umbriel-mcp-host-paused"))
}

pub fn is_host_input_paused() -> bool {
    HOST_PAUSED_IN_PROCESS.load(Ordering::Relaxed)
        || host_pause_flag_path().is_some_and(|path| path.exists())
}

pub fn host_guard_status() -> Value {
    let in_process = HOST_PAUSED_IN_PROCESS.load(Ordering::Relaxed);
    let flag_path = host_pause_flag_path();
    let flag_file_present = flag_path.as_ref().is_some_and(|p| p.exists());
    json!({
        "paused": in_process || flag_file_present,
        "in_process_paused": in_process,
        "flag_file_paused": flag_file_present,
        "flag_file": flag_path.map(|p| p.display().to_string()),
        "virtual_desktops_affected": false,
    })
}

pub fn set_host_input_paused(paused: bool, update_flag_file: bool) -> Result<Value> {
    HOST_PAUSED_IN_PROCESS.store(paused, Ordering::SeqCst);
    if update_flag_file && let Some(path) = host_pause_flag_path() {
        if paused {
            fs::write(&path, b"paused\n")
                .map_err(|e| anyhow!("cannot write {}: {e}", path.display()))?;
        } else if path.exists() {
            fs::remove_file(&path).map_err(|e| anyhow!("cannot remove {}: {e}", path.display()))?;
        }
    }
    Ok(host_guard_status())
}

pub fn ensure_session_input_allowed(session: &crate::session::SessionContext) -> Result<()> {
    if !session.is_host {
        return Ok(());
    }
    if is_host_input_paused() {
        return Err(anyhow!(
            "host desktop input is paused by host_input_guard; call host_input_guard(action=\"resume\") \
             or run `umbriel-mcp resume` to re-enable. Isolated virtual desktops are unaffected."
        ));
    }
    Ok(())
}

pub struct HostTakeoverGuard {
    stop: Arc<AtomicBool>,
    triggered: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<String>>>,
}

impl HostTakeoverGuard {
    pub fn start_for_host() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let triggered = Arc::new(AtomicBool::new(false));
        let reason = Arc::new(Mutex::new(None));

        let stop_bg = Arc::clone(&stop);
        let trig_bg = Arc::clone(&triggered);
        let reason_bg = Arc::clone(&reason);
        let host = crate::session::SessionContext::host();

        let _ = std::thread::Builder::new()
            .name("host-takeover-guard".to_owned())
            .spawn(move || {
                crate::session::with_session(host, || {
                    let Ok(mut stream) = crate::events::EventStream::connect(&["overview", "workspaces"]) else {
                        return;
                    };
                    let mut initial_overview: Option<bool> = None;
                    let mut initial_active_ws: Option<String> = None;
                    let deadline = Instant::now() + Duration::from_secs(70);
                    while !stop_bg.load(Ordering::Relaxed) {
                        match stream.next_until(deadline, &|| stop_bg.load(Ordering::Relaxed)) {
                            Ok(Some((event, data))) => {
                                if event == "overview" {
                                    let open = data.get("open").and_then(Value::as_bool).unwrap_or(false);
                                    if let Some(was_open) = initial_overview {
                                        if open && !was_open {
                                            *reason_bg.lock().unwrap_or_else(|p| p.into_inner()) = Some(
                                                "host desktop overview opened during batch execution".to_owned(),
                                            );
                                            trig_bg.store(true, Ordering::SeqCst);
                                            break;
                                        }
                                    } else {
                                        initial_overview = Some(open);
                                    }
                                } else if event == "workspaces" {
                                    let active = active_workspace_signature(&data);
                                    if let Some(ref was) = initial_active_ws {
                                        if *was != active {
                                            *reason_bg.lock().unwrap_or_else(|p| p.into_inner()) = Some(
                                                "host active workspace changed during batch execution".to_owned(),
                                            );
                                            trig_bg.store(true, Ordering::SeqCst);
                                            break;
                                        }
                                    } else {
                                        initial_active_ws = Some(active);
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                });
            });

        Self {
            stop,
            triggered,
            reason,
        }
    }

    pub fn is_triggered(&self) -> bool {
        self.triggered.load(Ordering::Relaxed) || is_host_input_paused()
    }

    pub fn reason(&self) -> Option<String> {
        if is_host_input_paused() {
            return Some("host desktop input was paused".to_owned());
        }
        self.reason
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

impl Drop for HostTakeoverGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn active_workspace_signature(data: &Value) -> String {
    let Some(list) = data.as_array() else {
        return String::new();
    };
    let mut active: Vec<String> = list
        .iter()
        .filter(|ws| ws.get("active").and_then(Value::as_bool) == Some(true))
        .filter_map(|ws| ws.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    active.sort();
    active.join(",")
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiffBbox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct DiffResult {
    pub changed: bool,
    pub dimensions_changed: bool,
    pub before_size: (u32, u32),
    pub after_size: (u32, u32),
    pub changed_pixels: u64,
    pub total_pixels: u64,
    pub changed_ratio: f64,
    pub bbox: Option<DiffBbox>,
}

pub fn diff_images(
    before: &DynamicImage,
    after: &DynamicImage,
    threshold: u8,
) -> Result<DiffResult> {
    let (bw, bh) = (before.width(), before.height());
    let (aw, ah) = (after.width(), after.height());
    let total = u64::from(bw.max(aw)) * u64::from(bh.max(ah));
    if total == 0 || total > MAX_CACHED_DIFF_PIXELS {
        return Err(anyhow!(
            "image dimensions ({bw}x{bh} vs {aw}x{ah}) are empty or too large to diff"
        ));
    }
    let a_rgb = before.to_rgb8();
    let b_rgb = after.to_rgb8();
    let (cw, ch) = (bw.min(aw), bh.min(ah));
    let mut changed_pixels: u64 = 0;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..ch {
        for x in 0..cw {
            let p1 = a_rgb.get_pixel(x, y).0;
            let p2 = b_rgb.get_pixel(x, y).0;
            let diff = p1[0]
                .abs_diff(p2[0])
                .max(p1[1].abs_diff(p2[1]))
                .max(p1[2].abs_diff(p2[2]));
            if diff > threshold {
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    let dimensions_changed = (bw, bh) != (aw, ah);
    if dimensions_changed {
        let overlap = u64::from(cw) * u64::from(ch);
        changed_pixels += total.saturating_sub(overlap);
        min_x = 0;
        min_y = 0;
        max_x = max_x.max(bw.max(aw) - 1);
        max_y = max_y.max(bh.max(ah) - 1);
    }
    let bbox = (changed_pixels > 0).then(|| DiffBbox {
        x: min_x,
        y: min_y,
        width: max_x - min_x + 1,
        height: max_y - min_y + 1,
    });
    Ok(DiffResult {
        changed: changed_pixels > 0,
        dimensions_changed,
        before_size: (bw, bh),
        after_size: (aw, ah),
        changed_pixels,
        total_pixels: total,
        changed_ratio: changed_pixels as f64 / total as f64,
        bbox,
    })
}

#[derive(Debug, Clone)]
pub struct TemplateMatch {
    pub found: bool,
    pub score: f64,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

struct TemplateData<'a> {
    centered: &'a [f64],
    w: usize,
    h: usize,
    norm: f64,
}

fn ncc_score(
    hay: &[u8],
    hay_w: usize,
    tpl: &TemplateData<'_>,
    ox: usize,
    oy: usize,
    sample_step: usize,
) -> f64 {
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for ty in (0..tpl.h).step_by(sample_step) {
        let row = (oy + ty) * hay_w + ox;
        for tx in (0..tpl.w).step_by(sample_step) {
            sum += f64::from(hay[row + tx]);
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }
    let mean = sum / count as f64;
    let mut dot = 0.0f64;
    let mut hay_sq = 0.0f64;
    let mut sub_tpl_sq = 0.0f64;
    for ty in (0..tpl.h).step_by(sample_step) {
        let h_row = (oy + ty) * hay_w + ox;
        let t_row = ty * tpl.w;
        for tx in (0..tpl.w).step_by(sample_step) {
            let hv = f64::from(hay[h_row + tx]) - mean;
            let tv = tpl.centered[t_row + tx];
            dot += hv * tv;
            hay_sq += hv * hv;
            if sample_step > 1 {
                sub_tpl_sq += tv * tv;
            }
        }
    }
    let denom = hay_sq.sqrt()
        * if sample_step == 1 {
            tpl.norm
        } else {
            sub_tpl_sq.sqrt()
        };
    if denom < 1e-6 {
        return 0.0;
    }
    (dot / denom).clamp(-1.0, 1.0)
}

pub fn find_template(
    haystack: &DynamicImage,
    needle: &DynamicImage,
    min_score: f64,
) -> Result<TemplateMatch> {
    let (hw, hh) = (haystack.width(), haystack.height());
    let (tw, th) = (needle.width(), needle.height());
    if tw < MIN_TEMPLATE_DIM || th < MIN_TEMPLATE_DIM {
        return Err(anyhow!(
            "template ({tw}x{th}) is too small; minimum is {MIN_TEMPLATE_DIM}x{MIN_TEMPLATE_DIM}"
        ));
    }
    if tw > MAX_TEMPLATE_DIM || th > MAX_TEMPLATE_DIM {
        return Err(anyhow!(
            "template ({tw}x{th}) exceeds maximum size of {MAX_TEMPLATE_DIM}x{MAX_TEMPLATE_DIM}"
        ));
    }
    if tw > hw || th > hh {
        return Err(anyhow!(
            "template ({tw}x{th}) is larger than target image ({hw}x{hh})"
        ));
    }

    let hay_gray = haystack.to_luma8();
    let tpl_gray = needle.to_luma8();
    let hay_raw = hay_gray.as_raw();
    let tpl_raw = tpl_gray.as_raw();
    let tpl_len = tpl_raw.len();
    let tpl_mean = tpl_raw.iter().map(|&p| f64::from(p)).sum::<f64>() / tpl_len as f64;
    let tpl_centered: Vec<f64> = tpl_raw.iter().map(|&p| f64::from(p) - tpl_mean).collect();
    let tpl_norm = tpl_centered.iter().map(|v| v * v).sum::<f64>().sqrt();
    if tpl_norm < 1e-3 {
        return Err(anyhow!(
            "template image is uniform/flat (zero contrast) and cannot be reliably matched"
        ));
    }

    let (hw_u, hh_u, tw_u, th_u) = (hw as usize, hh as usize, tw as usize, th as usize);
    let max_x = hw_u - tw_u;
    let max_y = hh_u - th_u;
    let coarse_stride = (tw_u.min(th_u) / 8).clamp(1, 4);
    let inner_step = if tw_u.min(th_u) >= 16 { 2 } else { 1 };

    let tpl_data = TemplateData {
        centered: &tpl_centered,
        w: tw_u,
        h: th_u,
        norm: tpl_norm,
    };
    let mut top: Vec<(f64, usize, usize)> = Vec::with_capacity(16);
    for oy in (0..=max_y).step_by(coarse_stride) {
        for ox in (0..=max_x).step_by(coarse_stride) {
            let s = ncc_score(hay_raw, hw_u, &tpl_data, ox, oy, inner_step);
            if top.len() < 12 || s > top.last().unwrap().0 {
                top.push((s, ox, oy));
                top.sort_by(|a, b| b.0.total_cmp(&a.0));
                top.truncate(12);
            }
        }
    }

    let mut best_score = -1.0f64;
    let mut best_pos = (0usize, 0usize);
    let mut checked = std::collections::HashSet::new();
    for &(_, cx, cy) in &top {
        let y0 = cy.saturating_sub(coarse_stride);
        let y1 = (cy + coarse_stride).min(max_y);
        let x0 = cx.saturating_sub(coarse_stride);
        let x1 = (cx + coarse_stride).min(max_x);
        for oy in y0..=y1 {
            for ox in x0..=x1 {
                if !checked.insert((ox, oy)) {
                    continue;
                }
                let s = ncc_score(hay_raw, hw_u, &tpl_data, ox, oy, 1);
                if s > best_score {
                    best_score = s;
                    best_pos = (ox, oy);
                }
            }
        }
    }

    // Color sanity check so distinct colors with identical grayscale luma don't false-match
    let hay_rgb = haystack.to_rgb8();
    let tpl_rgb = needle.to_rgb8();
    let mut color_err = 0u64;
    let mut samples = 0u64;
    let c_step = (tw_u.min(th_u) / 10).max(1);
    for ty in (0..th_u).step_by(c_step) {
        for tx in (0..tw_u).step_by(c_step) {
            let hp = hay_rgb
                .get_pixel((best_pos.0 + tx) as u32, (best_pos.1 + ty) as u32)
                .0;
            let tp = tpl_rgb.get_pixel(tx as u32, ty as u32).0;
            color_err += u64::from(hp[0].abs_diff(tp[0]))
                + u64::from(hp[1].abs_diff(tp[1]))
                + u64::from(hp[2].abs_diff(tp[2]));
            samples += 3;
        }
    }
    let mean_channel_err = if samples > 0 {
        color_err as f64 / samples as f64
    } else {
        0.0
    };
    let adjusted_score = (best_score - (mean_channel_err / 255.0) * 0.5).clamp(-1.0, 1.0);

    Ok(TemplateMatch {
        found: adjusted_score >= min_score,
        score: adjusted_score,
        x: best_pos.0 as u32,
        y: best_pos.1 as u32,
        width: tw,
        height: th,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    #[test]
    fn diff_images_detects_changed_region_and_bbox() {
        let before = DynamicImage::ImageRgb8(RgbImage::from_pixel(100, 80, Rgb([20, 20, 20])));
        let mut after_buf = RgbImage::from_pixel(100, 80, Rgb([20, 20, 20]));
        for y in 30..45 {
            for x in 40..60 {
                after_buf.put_pixel(x, y, Rgb([220, 40, 40]));
            }
        }
        let after = DynamicImage::ImageRgb8(after_buf);
        let diff = diff_images(&before, &after, 12).unwrap();
        assert!(diff.changed && !diff.dimensions_changed);
        assert_eq!(diff.changed_pixels, 20 * 15);
        assert_eq!(
            diff.bbox,
            Some(DiffBbox {
                x: 40,
                y: 30,
                width: 20,
                height: 15
            })
        );
        let same = diff_images(&before, &before, 12).unwrap();
        assert!(!same.changed && same.bbox.is_none());
    }

    #[test]
    fn find_template_locates_embedded_icon_accurately() {
        let mut hay = RgbImage::from_fn(200, 150, |x, y| {
            Rgb([((x * 3) % 40) as u8, ((y * 3) % 40) as u8, 30])
        });
        let tpl = RgbImage::from_fn(24, 20, |x, y| {
            if (x + y) % 4 == 0 {
                Rgb([240, 220, 40])
            } else if x < 12 {
                Rgb([30, 140, 230])
            } else {
                Rgb([210, 50, 90])
            }
        });
        for y in 0..20 {
            for x in 0..24 {
                hay.put_pixel(113 + x, 67 + y, *tpl.get_pixel(x, y));
            }
        }
        let m = find_template(
            &DynamicImage::ImageRgb8(hay),
            &DynamicImage::ImageRgb8(tpl),
            0.9,
        )
        .unwrap();
        assert!(m.found, "{m:?}");
        assert_eq!((m.x, m.y), (113, 67));
        assert!(m.score > 0.98, "score={}", m.score);
    }

    #[test]
    fn host_guard_blocks_only_host_and_allows_virtual_desktops() {
        let host = crate::session::SessionContext::host();
        let vd = crate::session::SessionContext::for_virtual(
            "vd-test".into(),
            "wayland-9".into(),
            PathBuf::from("/tmp"),
            "/tmp/umbriel-wayland-9.sock".into(),
        );
        set_host_input_paused(true, false).unwrap();
        assert!(ensure_session_input_allowed(&host).is_err());
        assert!(ensure_session_input_allowed(&vd).is_ok());
        set_host_input_paused(false, false).unwrap();
        assert!(ensure_session_input_allowed(&host).is_ok());
    }
}

use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

impl Rect {
    fn right(&self) -> i64 {
        self.x + self.width
    }

    fn bottom(&self) -> i64 {
        self.y + self.height
    }

    fn area(&self) -> i64 {
        self.width.max(0) * self.height.max(0)
    }

    pub fn overlap(&self, other: &Rect) -> i64 {
        let width = self.right().min(other.right()) - self.x.max(other.x);
        let height = self.bottom().min(other.bottom()) - self.y.max(other.y);
        width.max(0) * height.max(0)
    }

    pub fn contains_rect(&self, other: &Rect) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = self.right().min(other.right()) - x;
        let height = self.bottom().min(other.bottom()) - y;
        (width > 0 && height > 0).then_some(Rect {
            x,
            y,
            width,
            height,
        })
    }

    pub fn contains_point(&self, x: i64, y: i64) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    /// Exact closed segment-vs-box intersection using Liang-Barsky clipping
    /// against the integer pixel box `[x, right - 1] x [y, bottom - 1]`,
    /// returning the rounded intersection midpoint clamped inside the rect.
    pub fn segment_intersection_midpoint(
        &self,
        start: (i64, i64),
        end: (i64, i64),
    ) -> Option<(i64, i64)> {
        if self.width <= 0 || self.height <= 0 {
            return None;
        }
        let max_rx = self.right() - 1;
        let max_by = self.bottom() - 1;
        let min_x = self.x as f64;
        let max_x = max_rx as f64;
        let min_y = self.y as f64;
        let max_y = max_by as f64;
        let x0 = start.0 as f64;
        let y0 = start.1 as f64;
        let dx = (end.0 as f64) - (start.0 as f64);
        let dy = (end.1 as f64) - (start.1 as f64);

        let mut t0 = 0.0_f64;
        let mut t1 = 1.0_f64;
        for (p, q) in [
            (-dx, x0 - min_x),
            (dx, max_x - x0),
            (-dy, y0 - min_y),
            (dy, max_y - y0),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    return None;
                }
            } else {
                let r = q / p;
                if p < 0.0 {
                    if r > t1 {
                        return None;
                    }
                    if r > t0 {
                        t0 = r;
                    }
                } else {
                    if r < t0 {
                        return None;
                    }
                    if r < t1 {
                        t1 = r;
                    }
                }
            }
        }
        if t0 > t1 {
            return None;
        }
        let t_mid = (t0 + t1) * 0.5;
        let mx = ((x0 + dx * t_mid).round() as i64).clamp(self.x, max_rx);
        let my = ((y0 + dy * t_mid).round() as i64).clamp(self.y, max_by);
        Some((mx, my))
    }

    /// Exact closed segment-vs-box intersection using Liang-Barsky clipping
    /// against the integer pixel box `[x, right - 1] x [y, bottom - 1]`.
    pub fn intersects_segment(&self, start: (i64, i64), end: (i64, i64)) -> bool {
        self.segment_intersection_midpoint(start, end).is_some()
    }
}

fn number(entry: &Value, key: &str) -> Option<i64> {
    entry.get(key)?.as_i64()
}

pub fn window_rect(window: &Value) -> Option<Rect> {
    Some(Rect {
        x: number(window, "x")?,
        y: number(window, "y")?,
        width: number(window, "w")?,
        height: number(window, "h")?,
    })
}

pub fn output_rect(outputs: &[Value], name: &str) -> Option<Rect> {
    let output = outputs
        .iter()
        .find(|output| output.get("name").and_then(Value::as_str) == Some(name))?;
    let position = output.get("position")?;
    let size = output.get("logical_size")?;
    Some(Rect {
        x: number(position, "x")?,
        y: number(position, "y")?,
        width: number(size, "width")?,
        height: number(size, "height")?,
    })
}

fn enabled_output_rect(output: &Value) -> Option<Rect> {
    if flag(output, "enabled") == Some(false) {
        return None;
    }
    let position = output.get("position")?;
    let size = output.get("logical_size")?;
    let width = number(size, "width").filter(|w| *w > 0)?;
    let height = number(size, "height").filter(|h| *h > 0)?;
    Some(Rect {
        x: number(position, "x")?,
        y: number(position, "y")?,
        width,
        height,
    })
}

pub fn desktop_bounds(outputs: &[Value]) -> Option<Rect> {
    let mut valid = outputs.iter().filter_map(enabled_output_rect);
    let first = valid.next()?;
    let (min_x, min_y, max_x, max_y) = valid.fold(
        (first.x, first.y, first.right(), first.bottom()),
        |(min_x, min_y, max_x, max_y), rect| {
            (
                min_x.min(rect.x),
                min_y.min(rect.y),
                max_x.max(rect.right()),
                max_y.max(rect.bottom()),
            )
        },
    );
    Some(Rect {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
    })
}

pub fn output_info_containing_point(
    outputs: &[Value],
    x: i64,
    y: i64,
) -> Option<(Option<String>, Rect, f64)> {
    outputs.iter().find_map(|output| {
        let rect = enabled_output_rect(output)?;
        let name = output
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let scale = output
            .get("scale")
            .and_then(Value::as_f64)
            .filter(|s| s.is_finite() && *s > 0.0)
            .unwrap_or(1.0);
        rect.contains_point(x, y).then_some((name, rect, scale))
    })
}

#[cfg(test)]
pub fn output_containing_point(outputs: &[Value], x: i64, y: i64) -> Option<Rect> {
    output_info_containing_point(outputs, x, y).map(|(_, rect, _)| rect)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnScreen {
    Hidden,
    ScrolledOutOfView,
    PartlyInView,
    FullyInView,
}

impl OnScreen {
    pub fn any_part_shown(self) -> bool {
        matches!(self, OnScreen::PartlyInView | OnScreen::FullyInView)
    }
}

fn flag(window: &Value, key: &str) -> Option<bool> {
    window.get(key).and_then(Value::as_bool)
}

pub fn on_screen(window: &Value, outputs: &[Value]) -> OnScreen {
    let on_active_workspace = flag(window, "visible").unwrap_or(true);
    if !on_active_workspace || flag(window, "minimized") == Some(true) {
        return OnScreen::Hidden;
    }
    let output = window
        .get("output")
        .and_then(Value::as_str)
        .and_then(|name| output_rect(outputs, name));
    let (Some(rect), Some(output)) = (window_rect(window), output) else {
        return OnScreen::FullyInView;
    };
    if output.contains_rect(&rect) {
        OnScreen::FullyInView
    } else if output.overlap(&rect) > 0 {
        OnScreen::PartlyInView
    } else {
        OnScreen::ScrolledOutOfView
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoveringCertainty {
    Confirmed,
    UncertainLayer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Covering {
    pub description: String,
    pub hides_most_of_it: bool,
    pub area: Rect,
    pub certainty: CoveringCertainty,
}

const MOSTLY_HIDDEN_SHARE: f64 = 0.5;

fn covering(
    description: String,
    area: Rect,
    of: &Rect,
    modal: bool,
    certainty: CoveringCertainty,
) -> Covering {
    let share = of.overlap(&area) as f64 / of.area().max(1) as f64;
    Covering {
        description,
        hides_most_of_it: modal || share >= MOSTLY_HIDDEN_SHARE,
        area,
        certainty,
    }
}

pub fn things_drawn_over(window: &Value, windows: &[Value], layers: &[Value]) -> Vec<Covering> {
    let Some(rect) = window_rect(window) else {
        return Vec::new();
    };
    let target_fullscreen = flag(window, "fullscreen") == Some(true);
    let target_output = window.get("output").and_then(Value::as_str);
    let mut found = Vec::new();
    for layer in layers {
        let level = layer.get("layer").and_then(Value::as_str).unwrap_or("");
        let mapped = flag(layer, "mapped").unwrap_or(true);
        let explicitly_hidden = flag(layer, "visible") == Some(false);
        let empty_input_region = layer.get("input_region").and_then(Value::as_str) == Some("empty");
        if !mapped || explicitly_hidden || empty_input_region {
            continue;
        }
        let layer_output = layer.get("output").and_then(Value::as_str);
        if let (Some(w_out), Some(l_out)) = (target_output, layer_output)
            && w_out != l_out
        {
            continue;
        }
        // Under wlr-layer-shell, a fullscreen window is rendered above `top`, `bottom`,
        // and `background` layers; only `overlay` sits above fullscreen surfaces.
        let level_above = if target_fullscreen {
            level == "overlay"
        } else {
            matches!(level, "top" | "overlay")
        };
        if !level_above {
            continue;
        }
        let Some(layer_rect) = window_rect(layer) else {
            continue;
        };
        if rect.overlap(&layer_rect) == 0 {
            continue;
        }
        let modal =
            layer.get("keyboard_interactivity").and_then(Value::as_str) == Some("exclusive");
        let focused = flag(layer, "focused") == Some(true);
        let exclusive_zone = layer
            .get("exclusive_zone")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let explicitly_visible = flag(layer, "visible") == Some(true);
        let certainty =
            if level == "overlay" || modal || focused || exclusive_zone > 0 || explicitly_visible {
                CoveringCertainty::Confirmed
            } else {
                CoveringCertainty::UncertainLayer
            };
        let name = layer
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or("unnamed");
        found.push(covering(
            format!("the {level}-layer surface \"{name}\""),
            layer_rect,
            &rect,
            modal,
            certainty,
        ));
    }
    let id = window.get("id").and_then(Value::as_str);
    let is_tiled = |entry: &Value| {
        flag(entry, "floating") != Some(true) && flag(entry, "fullscreen") != Some(true)
    };
    let target_floats = flag(window, "floating") == Some(true);
    for other in windows {
        let same_workspace = other.get("workspace") == window.get("workspace");
        let drawn_above = flag(other, "fullscreen") == Some(true)
            || (flag(other, "floating") == Some(true) && !target_floats);
        let tiles_overlap = is_tiled(window) && is_tiled(other);
        if other.get("id").and_then(Value::as_str) == id
            || !same_workspace
            || !(drawn_above || tiles_overlap)
            || flag(other, "visible") == Some(false)
            || flag(other, "minimized") == Some(true)
        {
            continue;
        }
        let Some(other_rect) = window_rect(other) else {
            continue;
        };
        if rect.overlap(&other_rect) == 0 {
            continue;
        }
        let name = other.get("app_id").and_then(Value::as_str).unwrap_or("?");
        let other_id = other.get("id").and_then(Value::as_str).unwrap_or("?");
        let description = if drawn_above {
            format!("window {other_id} ({name})")
        } else {
            format!(
                "window {other_id} ({name}), whose tile overlaps this window's reported size; \
                 Umbriel clips each window to its own tile"
            )
        };
        found.push(covering(
            description,
            other_rect,
            &rect,
            false,
            CoveringCertainty::Confirmed,
        ));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::{OnScreen, on_screen, things_drawn_over};
    use serde_json::json;

    fn outputs() -> Vec<serde_json::Value> {
        vec![json!({"name": "DP-1", "position": {"x": 1920, "y": 0},
                    "logical_size": {"width": 1920, "height": 1080}})]
    }

    fn window(x: i64, visible: bool) -> serde_json::Value {
        json!({"id": "w", "output": "DP-1", "workspace": "DP-1:1", "visible": visible,
               "x": x, "y": 40, "w": 900, "h": 600})
    }

    #[test]
    fn a_window_on_the_active_workspace_can_still_be_scrolled_out_of_view() {
        assert_eq!(
            on_screen(&window(2000, true), &outputs()),
            OnScreen::FullyInView
        );
        assert_eq!(
            on_screen(&window(3500, true), &outputs()),
            OnScreen::PartlyInView
        );
        assert_eq!(
            on_screen(&window(4200, true), &outputs()),
            OnScreen::ScrolledOutOfView
        );
        assert_eq!(
            on_screen(&window(2000, false), &outputs()),
            OnScreen::Hidden
        );
        let minimized = json!({"visible": true, "minimized": true});
        assert_eq!(on_screen(&minimized, &outputs()), OnScreen::Hidden);
    }

    #[test]
    fn without_output_details_umbriels_visible_flag_decides() {
        assert_eq!(on_screen(&window(9000, true), &[]), OnScreen::FullyInView);
    }

    #[test]
    fn a_modal_menu_or_a_large_overlay_hides_the_window_and_a_toast_only_overlaps_it() {
        let target = window(2000, true);
        let session_menu = json!({"layer": "overlay", "namespace": "session-menu", "mapped": true,
                                   "keyboard_interactivity": "exclusive",
                                   "x": 2300, "y": 300, "w": 300, "h": 200});
        let toast = json!({"layer": "overlay", "namespace": "toast", "mapped": true,
                           "keyboard_interactivity": "none",
                           "x": 2700, "y": 40, "w": 300, "h": 80});
        let wallpaper = json!({"layer": "background", "namespace": "wallpaper", "mapped": true,
                               "x": 1920, "y": 0, "w": 1920, "h": 1080});

        let found = things_drawn_over(&target, &[], &[session_menu, toast, wallpaper]);

        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].hides_most_of_it && found[0].description.contains("session-menu"));
        assert!(!found[1].hides_most_of_it && found[1].description.contains("toast"));
    }

    #[test]
    fn overlapping_tiles_are_reported_because_each_window_is_clipped_to_its_own_tile() {
        let target = window(2883, true);
        let neighbour = json!({"id": "n", "app_id": "librewolf", "workspace": "DP-1:1",
                               "visible": true, "x": 1927, "y": 40, "w": 1906, "h": 600});
        let side_by_side = json!({"id": "s", "app_id": "kitty", "workspace": "DP-1:1",
                                  "visible": true, "x": 3783, "y": 40, "w": 50, "h": 600});

        let found = things_drawn_over(&target, &[target.clone(), neighbour, side_by_side], &[]);

        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].description.contains("librewolf") && found[0].description.contains("tile")
        );
    }

    #[test]
    fn floating_windows_are_drawn_over_tiled_ones_on_the_same_workspace() {
        let target = window(2000, true);
        let floating = json!({"id": "f", "app_id": "pavucontrol", "workspace": "DP-1:1",
                              "floating": true, "visible": true,
                              "x": 2000, "y": 40, "w": 800, "h": 500});
        let elsewhere = json!({"id": "e", "workspace": "DP-1:2", "floating": true,
                               "x": 2000, "y": 40, "w": 800, "h": 500});

        let found = things_drawn_over(&target, &[target.clone(), floating, elsewhere], &[]);

        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].hides_most_of_it && found[0].description.contains("pavucontrol"));
    }

    #[test]
    fn segment_intersection_catches_thin_obstacles_between_endpoints() {
        let obstacle = super::Rect {
            x: 100,
            y: 50,
            width: 2,
            height: 20,
        };
        assert!(obstacle.intersects_segment((0, 60), (200, 60)));
        assert!(obstacle.intersects_segment((90, 40), (110, 75)));
        assert!(!obstacle.intersects_segment((0, 49), (200, 49)));
        assert!(!obstacle.intersects_segment((0, 70), (200, 70)));
        assert!(obstacle.intersects_segment((101, 69), (101, 69)));
        assert!(!obstacle.intersects_segment((102, 69), (102, 69)));
    }

    #[test]
    fn output_containing_point_handles_negative_origins_and_disabled_outputs() {
        let outputs = vec![
            json!({"name": "LEFT", "enabled": true, "position": {"x": -1280, "y": -200},
                   "logical_size": {"width": 1280, "height": 1024}}),
            json!({"name": "MAIN", "enabled": true, "position": {"x": 0, "y": 0},
                   "logical_size": {"width": 1920, "height": 1080}}),
            json!({"name": "OFF", "enabled": false, "position": {"x": 1920, "y": 0},
                   "logical_size": {"width": 1920, "height": 1080}}),
        ];
        assert!(super::output_containing_point(&outputs, -1280, -200).is_some());
        assert!(super::output_containing_point(&outputs, -1, 0).is_some());
        assert!(super::output_containing_point(&outputs, 1919, 1079).is_some());
        assert!(super::output_containing_point(&outputs, 1920, 0).is_none());
        assert!(super::output_containing_point(&outputs, -1281, 0).is_none());
    }

    #[test]
    fn fullscreen_windows_ignore_top_layers_while_still_reporting_overlay_layers() {
        let fullscreen_win = json!({
            "id": "fs", "output": "DP-1", "workspace": "DP-1:1",
            "visible": true, "fullscreen": true,
            "x": 1920, "y": 0, "w": 1920, "h": 1080
        });
        let top_bar = json!({
            "layer": "top", "namespace": "auto-bar", "output": "DP-1",
            "mapped": true, "exclusive_zone": 0, "keyboard_interactivity": "none",
            "x": 2008, "y": 0, "w": 1744, "h": 40
        });
        let top_dock = json!({
            "layer": "top", "namespace": "dock", "output": "DP-1",
            "mapped": true, "exclusive_zone": 40, "keyboard_interactivity": "none",
            "x": 1920, "y": 0, "w": 1920, "h": 40
        });
        let overlay = json!({
            "layer": "overlay", "namespace": "osd", "output": "DP-1",
            "mapped": true, "keyboard_interactivity": "none",
            "x": 2100, "y": 100, "w": 200, "h": 80
        });
        let found = things_drawn_over(&fullscreen_win, &[], &[top_bar, top_dock, overlay]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].description.contains("osd"));
        assert_eq!(found[0].certainty, super::CoveringCertainty::Confirmed);
    }

    #[test]
    fn non_fullscreen_top_layer_certainty_distinguishes_exclusive_hidden_and_uncertain_layers() {
        let tiled = window(2000, true);
        let auto_hidden_top = json!({
            "layer": "top", "namespace": "auto-bar", "output": "DP-1",
            "mapped": true, "exclusive_zone": 0, "keyboard_interactivity": "none",
            "focused": false, "x": 2000, "y": 0, "w": 800, "h": 50
        });
        let exclusive_top = json!({
            "layer": "top", "namespace": "fixed-bar", "output": "DP-1",
            "mapped": true, "exclusive_zone": 40, "keyboard_interactivity": "none",
            "x": 2000, "y": 40, "w": 800, "h": 40
        });
        let explicitly_hidden = json!({
            "layer": "top", "namespace": "hidden-bar", "output": "DP-1",
            "mapped": true, "visible": false, "exclusive_zone": 0,
            "x": 2000, "y": 0, "w": 800, "h": 80
        });
        let empty_input = json!({
            "layer": "top", "namespace": "passthrough-bar", "output": "DP-1",
            "mapped": true, "input_region": "empty", "exclusive_zone": 0,
            "x": 2000, "y": 0, "w": 800, "h": 80
        });
        let other_output = json!({
            "layer": "top", "namespace": "other-bar", "output": "HDMI-A-1",
            "mapped": true, "exclusive_zone": 40,
            "x": 2000, "y": 0, "w": 800, "h": 80
        });
        let found = things_drawn_over(
            &tiled,
            &[],
            &[
                auto_hidden_top,
                exclusive_top,
                explicitly_hidden,
                empty_input,
                other_output,
            ],
        );
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].description.contains("auto-bar"));
        assert_eq!(found[0].certainty, super::CoveringCertainty::UncertainLayer);
        assert!(found[1].description.contains("fixed-bar"));
        assert_eq!(found[1].certainty, super::CoveringCertainty::Confirmed);
    }

    #[test]
    fn segment_midpoint_and_desktop_bounds_handle_edge_cases() {
        let bar = super::Rect {
            x: 100,
            y: 0,
            width: 20,
            height: 40,
        };
        assert_eq!(
            bar.segment_intersection_midpoint((0, 15), (1000, 15)),
            Some((110, 15))
        );
        assert_eq!(
            bar.segment_intersection_midpoint((90, 29), (110, 49)),
            Some((100, 39))
        );
        assert_eq!(bar.segment_intersection_midpoint((0, 40), (1000, 40)), None);
        assert!(
            bar.segment_intersection_midpoint((i64::MIN / 2 - 10, 5), (i64::MAX / 2 + 10, 5))
                .is_some_and(|(x, y)| bar.contains_point(x, y) && y == 5)
        );

        assert_eq!(super::desktop_bounds(&[]), None);
        let outputs = vec![
            json!({"name": "LEFT", "enabled": true, "position": {"x": -1280, "y": -200}, "logical_size": {"width": 1280, "height": 1024}}),
            json!({"name": "MAIN", "position": {"x": 0, "y": 0}, "logical_size": {"width": 1920, "height": 1080}}),
            json!({"name": "OFF", "enabled": false, "position": {"x": 1920, "y": 0}, "logical_size": {"width": 1920, "height": 1080}}),
        ];
        assert_eq!(
            super::desktop_bounds(&outputs),
            Some(super::Rect {
                x: -1280,
                y: -200,
                width: 3200,
                height: 1280,
            })
        );
    }
}

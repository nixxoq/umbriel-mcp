use crate::input::{self, DragWaypoint};
use crate::keyboard;
use crate::profile::Profile;
use crate::saving;
use crate::screen;
use anyhow::{Result, anyhow};
use rmcp::schemars;
use serde::Deserialize;
use serde_json::{Value, json};

pub const MAX_STEPS: usize = 64;
pub const MAX_BATCH_DURATION_MS: u64 = 60_000;
pub const MAX_BATCH_SCREENSHOTS: usize = 4;
pub const MAX_BATCH_SCREENSHOT_WIDTH: u32 = 1920;
pub const MAX_BATCH_IMAGE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub struct DragPointRequest {
    pub x: i32,
    pub y: i32,
    /// Optional duration in milliseconds for the segment ending at this waypoint (omit on points[0])
    pub duration_ms: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, schemars::JsonSchema)]
pub struct RegionRequest {
    /// Left edge in absolute screen coordinates
    pub x: i64,
    /// Top edge in absolute screen coordinates
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

impl From<RegionRequest> for screen::Region {
    fn from(region: RegionRequest) -> Self {
        Self {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunStepsRequest {
    /// Ordered sequence of 1 to 64 steps to execute under a single input lock
    pub steps: Vec<BatchStep>,
    /// Optional default window_id applied to steps that omit their own window_id (for get_pixel,
    /// omit both batch and step window_id to read the visible desktop, or set window_id to read
    /// that window via native window capture)
    pub window_id: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BatchStep {
    MouseMove {
        x: i32,
        y: i32,
        window_id: Option<String>,
        modifiers: Option<Vec<String>>,
        hold_keys: Option<Vec<String>>,
    },
    MouseClick {
        button: Option<String>,
        double: Option<bool>,
        x: Option<i32>,
        y: Option<i32>,
        window_id: Option<String>,
        modifiers: Option<Vec<String>>,
        hold_keys: Option<Vec<String>>,
    },
    MouseScroll {
        direction: Option<String>,
        amount: Option<i32>,
        x: Option<i32>,
        y: Option<i32>,
        window_id: Option<String>,
        modifiers: Option<Vec<String>>,
        hold_keys: Option<Vec<String>>,
    },
    MouseDrag {
        from_x: Option<i32>,
        from_y: Option<i32>,
        to_x: Option<i32>,
        to_y: Option<i32>,
        points: Option<Vec<DragPointRequest>>,
        button: Option<String>,
        window_id: Option<String>,
        duration_ms: Option<u32>,
        modifiers: Option<Vec<String>>,
        hold_keys: Option<Vec<String>>,
    },
    TypeText {
        text: String,
        window_id: Option<String>,
        delay_ms: Option<u32>,
    },
    KeyPress {
        keys: String,
        window_id: Option<String>,
    },
    Wait {
        duration_ms: u32,
    },
    FocusWindow {
        window_id: Option<String>,
        warp_cursor: Option<bool>,
    },
    /// Sample a pixel at logical `(x, y)` (or relative to `window_id` when given); returns
    /// `monitor_native_x`/`monitor_native_y` and `capture_x`/`capture_y` (plus legacy `native_x`/`native_y` aliases)
    GetPixel {
        /// Logical x coordinate (screen-relative on the visible desktop, or relative to
        /// window_id's top-left when window_id is given)
        x: i32,
        /// Logical y coordinate (screen-relative on the visible desktop, or relative to
        /// window_id's top-left when window_id is given)
        y: i32,
        /// Sample this window via native window capture independently of focus/occlusion; omit
        /// (and omit batch window_id) to sample the visible desktop
        window_id: Option<String>,
        /// Square neighborhood width in native pixels: 1 (default), 3, or 5
        sample_size: Option<u32>,
    },
    Screenshot {
        output: Option<String>,
        window_id: Option<String>,
        region: Option<RegionRequest>,
        save_to: Option<String>,
        max_width: Option<u32>,
    },
}

impl BatchStep {
    pub fn action_name(&self) -> &'static str {
        match self {
            BatchStep::MouseMove { .. } => "mouse_move",
            BatchStep::MouseClick { .. } => "mouse_click",
            BatchStep::MouseScroll { .. } => "mouse_scroll",
            BatchStep::MouseDrag { .. } => "mouse_drag",
            BatchStep::TypeText { .. } => "type_text",
            BatchStep::KeyPress { .. } => "key_press",
            BatchStep::Wait { .. } => "wait",
            BatchStep::FocusWindow { .. } => "focus_window",
            BatchStep::GetPixel { .. } => "get_pixel",
            BatchStep::Screenshot { .. } => "screenshot",
        }
    }

    pub fn permitted_tool_name(&self) -> &'static str {
        match self {
            BatchStep::Wait { .. } => "run_steps",
            other => other.action_name(),
        }
    }
}

pub fn normalize_drag_waypoints(
    from_x: Option<i32>,
    from_y: Option<i32>,
    to_x: Option<i32>,
    to_y: Option<i32>,
    points: Option<&[DragPointRequest]>,
) -> Result<Vec<DragWaypoint>> {
    match (points, from_x, from_y, to_x, to_y) {
        (Some(points), None, None, None, None) => {
            if points.len() < 2 {
                return Err(anyhow!(
                    "mouse_drag points must contain at least 2 waypoints"
                ));
            }
            if points.len() > input::MAX_DRAG_POINTS {
                return Err(anyhow!(
                    "mouse_drag points accepts at most {} waypoints, got {}",
                    input::MAX_DRAG_POINTS,
                    points.len()
                ));
            }
            Ok(points
                .iter()
                .map(|p| DragWaypoint {
                    x: p.x,
                    y: p.y,
                    duration_ms: p.duration_ms,
                })
                .collect())
        }
        (None, Some(fx), Some(fy), Some(tx), Some(ty)) => Ok(vec![
            DragWaypoint {
                x: fx,
                y: fy,
                duration_ms: None,
            },
            DragWaypoint {
                x: tx,
                y: ty,
                duration_ms: None,
            },
        ]),
        (Some(_), _, _, _, _) => Err(anyhow!(
            "give either points or from_x/from_y/to_x/to_y, not both"
        )),
        (None, _, _, _, _) => Err(anyhow!(
            "give either points ([{{x, y}}, ...]) or all of from_x, from_y, to_x, to_y"
        )),
    }
}

pub fn validate_batch(request: &RunStepsRequest, profile: Profile) -> Result<()> {
    if let Some(id) = request.window_id.as_deref()
        && id.trim().is_empty()
    {
        return Err(anyhow!("window_id must not be empty"));
    }
    if request.steps.is_empty() {
        return Err(anyhow!("run_steps requires at least 1 step"));
    }
    if request.steps.len() > MAX_STEPS {
        return Err(anyhow!(
            "run_steps accepts at most {MAX_STEPS} steps, got {}",
            request.steps.len()
        ));
    }

    let mut total_planned_ms: u64 = 0;
    let mut screenshot_count: usize = 0;
    let home = std::env::var("HOME").ok();

    for (index, step) in request.steps.iter().enumerate() {
        let action = step.action_name();
        profile
            .permit_tool(step.permitted_tool_name())
            .map_err(|reason| anyhow!("step {index} ({action}): {reason}"))?;

        let fail = |err: anyhow::Error| anyhow!("step {index} ({action}): {err}");
        match step {
            BatchStep::MouseMove {
                modifiers,
                hold_keys,
                ..
            } => {
                keyboard::parse_held_keys(modifiers.as_deref(), hold_keys.as_deref())
                    .map_err(fail)?;
            }
            BatchStep::MouseClick {
                button,
                double,
                x,
                y,
                modifiers,
                hold_keys,
                ..
            } => {
                input::pointer_button_code(button.as_deref().unwrap_or("left")).map_err(fail)?;
                keyboard::parse_held_keys(modifiers.as_deref(), hold_keys.as_deref())
                    .map_err(fail)?;
                if x.is_some() != y.is_some() {
                    return Err(anyhow!(
                        "step {index} ({action}): give both x and y, or neither"
                    ));
                }
                if double.unwrap_or(false) {
                    total_planned_ms = total_planned_ms.saturating_add(100);
                }
            }
            BatchStep::MouseScroll {
                direction,
                amount,
                x,
                y,
                modifiers,
                hold_keys,
                ..
            } => {
                let dir = direction.as_deref().unwrap_or("down");
                let amt = amount.unwrap_or(3);
                input::resolve_scroll_axis(dir, amt).map_err(fail)?;
                if x.is_some() != y.is_some() {
                    return Err(anyhow!(
                        "step {index} ({action}): give both x and y, or neither"
                    ));
                }
                keyboard::parse_held_keys(modifiers.as_deref(), hold_keys.as_deref())
                    .map_err(fail)?;
            }
            BatchStep::MouseDrag {
                from_x,
                from_y,
                to_x,
                to_y,
                points,
                button,
                duration_ms,
                modifiers,
                hold_keys,
                ..
            } => {
                input::pointer_button_code(button.as_deref().unwrap_or("left")).map_err(fail)?;
                keyboard::parse_held_keys(modifiers.as_deref(), hold_keys.as_deref())
                    .map_err(fail)?;
                let waypoints =
                    normalize_drag_waypoints(*from_x, *from_y, *to_x, *to_y, points.as_deref())
                        .map_err(fail)?;
                let seg_durations =
                    input::resolve_segment_durations(&waypoints, *duration_ms).map_err(fail)?;
                let drag_ms: u64 = seg_durations.into_iter().map(u64::from).sum();
                total_planned_ms = total_planned_ms.saturating_add(drag_ms);
            }
            BatchStep::TypeText { text, delay_ms, .. } => {
                for chunk in keyboard::split_into_keymap_sized_chunks(text) {
                    keyboard::keys_for_text(chunk).map_err(fail)?;
                }
                let count = text.chars().count() as u64;
                let delay = u64::from(delay_ms.unwrap_or(0));
                total_planned_ms = total_planned_ms.saturating_add(count.saturating_mul(delay));
            }
            BatchStep::KeyPress { keys, .. } => {
                keyboard::parse_chord(keys).map_err(fail)?;
            }
            BatchStep::Wait { duration_ms } => {
                if u64::from(*duration_ms) > MAX_BATCH_DURATION_MS {
                    return Err(anyhow!(
                        "step {index} ({action}): duration_ms must be at most {MAX_BATCH_DURATION_MS}"
                    ));
                }
                total_planned_ms = total_planned_ms.saturating_add(u64::from(*duration_ms));
            }
            BatchStep::FocusWindow { window_id, .. } => {
                let effective = window_id
                    .as_deref()
                    .or(request.window_id.as_deref())
                    .map(str::trim)
                    .filter(|id| !id.is_empty());
                if effective.is_none() {
                    return Err(anyhow!(
                        "step {index} ({action}): focus_window requires a window_id (on the step or batch)"
                    ));
                }
            }
            BatchStep::GetPixel {
                window_id,
                sample_size,
                ..
            } => {
                if let Some(id) = window_id.as_deref()
                    && id.trim().is_empty()
                {
                    return Err(anyhow!(
                        "step {index} ({action}): window_id must not be empty"
                    ));
                }
                screen::validate_sample_size(sample_size.unwrap_or(1)).map_err(fail)?;
            }
            BatchStep::Screenshot {
                output,
                window_id,
                region,
                save_to,
                max_width,
            } => {
                screenshot_count += 1;
                if screenshot_count > MAX_BATCH_SCREENSHOTS {
                    return Err(anyhow!(
                        "step {index} ({action}): run_steps allows at most {MAX_BATCH_SCREENSHOTS} screenshot steps per batch"
                    ));
                }
                let eff_window = if output.is_some() || region.is_some() {
                    window_id.clone()
                } else {
                    window_id.clone().or_else(|| request.window_id.clone())
                };
                screen::Area::from_choice(
                    output.clone(),
                    eff_window,
                    region.clone().map(Into::into),
                )
                .map_err(fail)?;
                let width = max_width.unwrap_or(screen::DEFAULT_MAX_WIDTH);
                if width == 0 || width > MAX_BATCH_SCREENSHOT_WIDTH {
                    return Err(anyhow!(
                        "step {index} ({action}): max_width must be between 1 and {MAX_BATCH_SCREENSHOT_WIDTH}"
                    ));
                }
                if let Some(path) = save_to.as_deref() {
                    saving::expanded(path, home.as_deref()).map_err(fail)?;
                }
            }
        }
    }

    if total_planned_ms > MAX_BATCH_DURATION_MS {
        return Err(anyhow!(
            "total planned batch duration ({total_planned_ms} ms) exceeds maximum {MAX_BATCH_DURATION_MS} ms"
        ));
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn batch_summary_json(
    ok: bool,
    completed_steps: usize,
    total_steps: usize,
    stopped_at: Option<usize>,
    cancelled: bool,
    timed_out: bool,
    error: Option<&str>,
    results: Vec<Value>,
    focus: &str,
) -> Value {
    json!({
        "ok": ok,
        "completed_steps": completed_steps,
        "total_steps": total_steps,
        "stopped_at": stopped_at,
        "cancelled": cancelled,
        "timed_out": timed_out,
        "error": error,
        "results": results,
        "focus": focus,
    })
}

#[cfg(test)]
mod tests {
    use super::{BatchStep, MAX_BATCH_DURATION_MS, MAX_STEPS, RunStepsRequest, validate_batch};
    use crate::profile::Profile;

    #[test]
    fn validate_batch_enforces_bounds_profiles_and_window_ids() {
        let check_err = |req: RunStepsRequest, profile: Profile, needle: &str| {
            let msg = validate_batch(&req, profile).unwrap_err().to_string();
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
        };
        check_err(
            RunStepsRequest {
                steps: vec![],
                window_id: None,
            },
            Profile::Full,
            "at least 1",
        );
        check_err(
            RunStepsRequest {
                steps: (0..=MAX_STEPS)
                    .map(|_| BatchStep::Wait { duration_ms: 1 })
                    .collect(),
                window_id: None,
            },
            Profile::Full,
            "at most",
        );
        check_err(
            RunStepsRequest {
                steps: vec![
                    BatchStep::Wait {
                        duration_ms: 35_000,
                    },
                    BatchStep::Wait {
                        duration_ms: 30_000,
                    },
                ],
                window_id: None,
            },
            Profile::Full,
            &MAX_BATCH_DURATION_MS.to_string(),
        );
        check_err(
            RunStepsRequest {
                steps: (0..5)
                    .map(|_| BatchStep::Screenshot {
                        output: None,
                        window_id: None,
                        region: None,
                        save_to: None,
                        max_width: None,
                    })
                    .collect(),
                window_id: None,
            },
            Profile::Full,
            "step 4 (screenshot)",
        );
        check_err(
            RunStepsRequest {
                steps: vec![
                    BatchStep::GetPixel {
                        x: 1,
                        y: 1,
                        window_id: None,
                        sample_size: Some(1),
                    },
                    BatchStep::KeyPress {
                        keys: "Ctrl+N".into(),
                        window_id: None,
                    },
                ],
                window_id: None,
            },
            Profile::ReadOnly,
            "step 1 (key_press)",
        );
        check_err(
            RunStepsRequest {
                steps: vec![BatchStep::Wait { duration_ms: 5 }],
                window_id: Some("   ".into()),
            },
            Profile::Full,
            "window_id must not be empty",
        );
        check_err(
            RunStepsRequest {
                steps: vec![BatchStep::GetPixel {
                    x: 1,
                    y: 1,
                    window_id: Some(String::new()),
                    sample_size: None,
                }],
                window_id: None,
            },
            Profile::Full,
            "step 0 (get_pixel)",
        );
    }
}

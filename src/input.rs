use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::io::Read;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use wayland_client::protocol::{wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1;
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};
use wl_clipboard_rs::copy;
use wl_clipboard_rs::paste::{self, ClipboardType, MimeType as PasteMimeType, Seat};

pub const DEFAULT_DRAG_DURATION_MS: u32 = 250;
pub const MAX_DRAG_DURATION_MS: u32 = 30_000;
pub const MAX_DRAG_POINTS: usize = 512;

const DRAG_STEP_INTERVAL_MS: u32 = 8;
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(5);
const DOUBLE_CLICK_GAP: Duration = Duration::from_millis(100);
const TARGET_CHECK_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragWaypoint {
    pub x: i32,
    pub y: i32,
    pub duration_ms: Option<u32>,
}

pub(crate) fn wayland_timestamp_ms() -> u32 {
    static INPUT_EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = INPUT_EPOCH.get_or_init(Instant::now);
    (epoch.elapsed().as_millis() + 1).min(u32::MAX as u128) as u32
}

pub(crate) fn sleep_cancellable(target: Instant, is_cancelled: &impl Fn() -> bool) -> Result<()> {
    loop {
        if is_cancelled() {
            return Err(anyhow!("input operation was cancelled"));
        }
        let now = Instant::now();
        if now >= target {
            return Ok(());
        }
        let remaining = target.saturating_duration_since(now);
        std::thread::sleep(remaining.min(CANCEL_POLL_INTERVAL));
    }
}

pub(crate) struct InputLock {
    locked: Mutex<bool>,
    available: Condvar,
}

pub(crate) struct InputLockGuard<'a> {
    lock: &'a InputLock,
}

impl InputLock {
    pub(crate) const fn new() -> Self {
        Self {
            locked: Mutex::new(false),
            available: Condvar::new(),
        }
    }

    pub(crate) fn acquire(&self, is_cancelled: &impl Fn() -> bool) -> Result<InputLockGuard<'_>> {
        let mut locked = self
            .locked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *locked {
            if is_cancelled() {
                return Err(anyhow!(
                    "input operation was cancelled while waiting for another input operation to finish"
                ));
            }
            let (guard, _) = self
                .available
                .wait_timeout(locked, CANCEL_POLL_INTERVAL)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            locked = guard;
        }
        if is_cancelled() {
            return Err(anyhow!("input operation was cancelled"));
        }
        *locked = true;
        Ok(InputLockGuard { lock: self })
    }
}

impl Drop for InputLockGuard<'_> {
    fn drop(&mut self) {
        let mut locked = self
            .lock
            .locked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *locked = false;
        self.lock.available.notify_one();
    }
}

#[derive(Clone, Copy)]
struct DesktopLayout {
    origin_x: i64,
    origin_y: i64,
    width: u32,
    height: u32,
}

impl DesktopLayout {
    fn from_outputs(outputs: &[Value]) -> Result<Self> {
        let mut enabled_outputs = outputs.iter().filter(|output| {
            output
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        let first = enabled_outputs
            .next()
            .ok_or_else(|| anyhow!("Umbriel reports no enabled outputs"))?;
        let mut min_x = output_position(first, "x")?;
        let mut min_y = output_position(first, "y")?;
        let mut max_x = min_x + output_dimension(first, "width")?;
        let mut max_y = min_y + output_dimension(first, "height")?;
        for output in enabled_outputs {
            let x = output_position(output, "x")?;
            let y = output_position(output, "y")?;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x + output_dimension(output, "width")?);
            max_y = max_y.max(y + output_dimension(output, "height")?);
        }
        let width = u32::try_from(max_x - min_x)
            .context("Umbriel desktop layout width is outside the supported range")?;
        let height = u32::try_from(max_y - min_y)
            .context("Umbriel desktop layout height is outside the supported range")?;
        if width == 0 || height == 0 {
            return Err(anyhow!("Umbriel reports an empty desktop layout"));
        }
        Ok(Self {
            origin_x: min_x,
            origin_y: min_y,
            width,
            height,
        })
    }

    fn absolute_position(self, x: i32, y: i32) -> Result<(u32, u32)> {
        let relative_x = i64::from(x) - self.origin_x;
        let relative_y = i64::from(y) - self.origin_y;
        if relative_x < 0
            || relative_y < 0
            || relative_x >= i64::from(self.width)
            || relative_y >= i64::from(self.height)
        {
            return Err(anyhow!(
                "pointer position ({x},{y}) is outside Umbriel's desktop layout"
            ));
        }
        Ok((relative_x as u32, relative_y as u32))
    }
}

fn output_position(output: &Value, axis: &str) -> Result<i64> {
    output
        .get("position")
        .and_then(|position| position.get(axis))
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow!("Umbriel output is missing position.{axis}"))
}

fn output_dimension(output: &Value, dimension: &str) -> Result<i64> {
    output
        .get("logical_size")
        .and_then(|size| size.get(dimension))
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .ok_or_else(|| anyhow!("Umbriel output is missing a valid logical_size.{dimension}"))
}

#[derive(Default)]
pub(crate) struct InputGlobals {
    pub(crate) seat: Option<wl_seat::WlSeat>,
    pointer_manager: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    pub(crate) keyboard_manager:
        Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
}

pub fn input_protocol_support() -> Result<(bool, bool)> {
    let (_connection, _queue, globals) = discover_input_globals()?;
    Ok((
        globals.pointer_manager.is_some(),
        globals.keyboard_manager.is_some(),
    ))
}

pub(crate) fn discover_input_globals()
-> Result<(Connection, EventQueue<InputGlobals>, InputGlobals)> {
    let connection = crate::session::current().connect_wayland()?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut globals = InputGlobals::default();
    queue
        .roundtrip(&mut globals)
        .context("could not discover Wayland input protocols")?;
    Ok((connection, queue, globals))
}

impl Dispatch<wl_registry::WlRegistry, ()> for InputGlobals {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_seat" if state.seat.is_none() => {
                state.seat = Some(registry.bind(name, version.min(7), queue, ()))
            }
            "zwlr_virtual_pointer_manager_v1" if state.pointer_manager.is_none() => {
                state.pointer_manager = Some(registry.bind(name, version.min(2), queue, ()))
            }
            "zwp_virtual_keyboard_manager_v1" if state.keyboard_manager.is_none() => {
                state.keyboard_manager = Some(registry.bind(name, version.min(1), queue, ()))
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for InputGlobals {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, ()> for InputGlobals {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
        _: zwlr_virtual_pointer_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1, ()> for InputGlobals {
    fn event(
        _: &mut Self,
        _: &zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
        _: zwlr_virtual_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, ()> for InputGlobals {
    fn event(
        _: &mut Self,
        _: &zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        _: zwp_virtual_keyboard_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

trait PointerSink {
    fn validate_position(&self, x: i32, y: i32) -> Result<()>;
    fn move_to(&mut self, x: i32, y: i32) -> Result<()>;
    fn button(&mut self, code: u32, state: wl_pointer::ButtonState) -> Result<()>;
    fn scroll(&mut self, direction: &str, amount: i32) -> Result<()>;
    fn is_disconnected(&self) -> bool;
}

pub(crate) struct WaylandPointer {
    connection: Connection,
    _queue: EventQueue<InputGlobals>,
    _globals: InputGlobals,
    pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    layout: DesktopLayout,
    disconnected: bool,
}

impl WaylandPointer {
    fn connect() -> Result<Self> {
        let (connection, mut queue, mut globals) = discover_input_globals()?;
        let queue_handle = queue.handle();
        let seat = globals
            .seat
            .as_ref()
            .ok_or_else(|| anyhow!("Umbriel does not advertise the Wayland seat protocol"))?;
        let manager = globals.pointer_manager.as_ref().ok_or_else(|| {
            anyhow!(
                "Umbriel does not expose zwlr_virtual_pointer_manager_v1; check for a restricted Wayland session"
            )
        })?;
        let output_response = crate::ipc::query("outputs")?;
        let outputs = output_response
            .as_array()
            .ok_or_else(|| anyhow!("Umbriel returned an invalid output list"))?;
        let layout = DesktopLayout::from_outputs(outputs)?;
        let pointer = manager.create_virtual_pointer(Some(seat), &queue_handle, ());
        queue
            .roundtrip(&mut globals)
            .context("could not initialize Umbriel's virtual pointer")?;
        Ok(Self {
            connection,
            _queue: queue,
            _globals: globals,
            pointer,
            layout,
            disconnected: false,
        })
    }

    fn flush(&mut self, action: &str) -> Result<()> {
        if let Err(error) = self.connection.flush() {
            self.disconnected = true;
            return Err(error)
                .with_context(|| format!("could not send virtual pointer {action} to Wayland"));
        }
        Ok(())
    }
}

impl Drop for WaylandPointer {
    fn drop(&mut self) {
        self.pointer.destroy();
        let _ = self.connection.flush();
    }
}

impl PointerSink for WaylandPointer {
    fn validate_position(&self, x: i32, y: i32) -> Result<()> {
        self.layout.absolute_position(x, y).map(|_| ())
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        let (x, y) = self.layout.absolute_position(x, y)?;
        self.pointer.motion_absolute(
            wayland_timestamp_ms(),
            x,
            y,
            self.layout.width,
            self.layout.height,
        );
        self.pointer.frame();
        self.flush("movement")
    }

    fn button(&mut self, code: u32, state: wl_pointer::ButtonState) -> Result<()> {
        self.pointer.button(wayland_timestamp_ms(), code, state);
        self.pointer.frame();
        self.flush("button")
    }

    fn scroll(&mut self, direction: &str, amount: i32) -> Result<()> {
        let (axis, signed_notches) = resolve_scroll_axis(direction, amount)?;
        self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
        self.pointer.axis_discrete(
            wayland_timestamp_ms(),
            axis,
            f64::from(signed_notches) * WHEEL_PIXELS_PER_NOTCH,
            signed_notches,
        );
        self.pointer.frame();
        self.flush("scroll")
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected
    }
}

const WHEEL_PIXELS_PER_NOTCH: f64 = 15.0;

pub(crate) fn resolve_scroll_axis(direction: &str, amount: i32) -> Result<(wl_pointer::Axis, i32)> {
    if amount <= 0 {
        return Err(anyhow!("scroll amount must be positive, got {amount}"));
    }
    match direction {
        "down" => Ok((wl_pointer::Axis::VerticalScroll, amount)),
        "up" => Ok((wl_pointer::Axis::VerticalScroll, -amount)),
        "right" => Ok((wl_pointer::Axis::HorizontalScroll, amount)),
        "left" => Ok((wl_pointer::Axis::HorizontalScroll, -amount)),
        other => Err(anyhow!(
            "unknown direction {other}; expected up, down, left or right"
        )),
    }
}

pub(crate) fn with_cached_device<D, T>(
    slot: &Mutex<Option<D>>,
    connect: impl FnOnce() -> Result<D>,
    is_disconnected: impl Fn(&D) -> bool,
    action: impl FnOnce(&mut D) -> Result<T>,
) -> Result<T> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(connect()?);
    }
    let device = guard.as_mut().expect("cached device connected");
    let outcome = action(device);
    if is_disconnected(device) {
        *guard = None;
    }
    outcome
}

fn with_cached_pointer<P: PointerSink, T>(
    slot: &Mutex<Option<P>>,
    connect: impl FnOnce() -> Result<P>,
    action: impl FnOnce(&mut P) -> Result<T>,
) -> Result<T> {
    with_cached_device(slot, connect, PointerSink::is_disconnected, action)
}

fn with_wayland_pointer_unlocked<T>(
    action: impl FnOnce(&mut WaylandPointer) -> Result<T>,
) -> Result<T> {
    let session = crate::session::current();
    with_cached_pointer(&session.pointer, WaylandPointer::connect, action)
}

pub(crate) fn pointer_button_code(button: &str) -> Result<u32> {
    match button {
        "left" => Ok(0x110),
        "right" => Ok(0x111),
        "middle" => Ok(0x112),
        "side" => Ok(0x116),
        "forward" => Ok(0x115),
        other => Err(anyhow!(
            "unknown button {other}; expected left, right, middle, side or forward"
        )),
    }
}

struct HeldButton<'a, P: PointerSink> {
    pointer: &'a mut P,
    code: u32,
    released: bool,
}

impl<'a, P: PointerSink> HeldButton<'a, P> {
    fn press(pointer: &'a mut P, code: u32) -> Result<Self> {
        pointer.button(code, wl_pointer::ButtonState::Pressed)?;
        Ok(Self {
            pointer,
            code,
            released: false,
        })
    }

    fn release(mut self) -> Result<()> {
        self.released = true;
        self.pointer
            .button(self.code, wl_pointer::ButtonState::Released)
    }
}

impl<P: PointerSink> Drop for HeldButton<'_, P> {
    fn drop(&mut self) {
        if !self.released {
            let _ = self
                .pointer
                .button(self.code, wl_pointer::ButtonState::Released);
        }
    }
}

fn annotate_pointer_disconnect(outcome: Result<()>, disconnected: bool) -> Result<()> {
    match outcome {
        Err(err) if disconnected => Err(err.context(
            "Wayland connection was lost while mouse button was held; explicit release could not \
             be confirmed (the compositor clears virtual pointer state on disconnect)",
        )),
        other => other,
    }
}

pub(crate) fn resolve_segment_durations(
    waypoints: &[DragWaypoint],
    global_duration_ms: Option<u32>,
) -> Result<Vec<u32>> {
    if waypoints.len() < 2 {
        return Err(anyhow!("mouse_drag requires at least 2 points"));
    }
    if waypoints.len() > MAX_DRAG_POINTS {
        return Err(anyhow!(
            "mouse_drag accepts at most {MAX_DRAG_POINTS} points, got {}",
            waypoints.len()
        ));
    }
    if waypoints[0].duration_ms.is_some() {
        return Err(anyhow!(
            "points[0].duration_ms is not allowed; per-point duration_ms applies to the segment \
             ending at points[i] (i >= 1)"
        ));
    }
    if global_duration_ms.is_some_and(|g| g > MAX_DRAG_DURATION_MS) {
        return Err(anyhow!(
            "duration_ms must be between 0 and {MAX_DRAG_DURATION_MS}"
        ));
    }

    let mut durations = vec![0u32; waypoints.len() - 1];
    let mut explicit_sum = 0u64;
    let mut unspecified = Vec::new();
    for (seg_idx, wp) in waypoints[1..].iter().enumerate() {
        match wp.duration_ms {
            Some(ms) if ms > MAX_DRAG_DURATION_MS => {
                return Err(anyhow!(
                    "points[{}].duration_ms must be between 0 and {MAX_DRAG_DURATION_MS}",
                    seg_idx + 1
                ));
            }
            Some(ms) => {
                durations[seg_idx] = ms;
                explicit_sum += u64::from(ms);
            }
            None => unspecified.push(seg_idx),
        }
    }
    if explicit_sum > u64::from(MAX_DRAG_DURATION_MS) {
        return Err(anyhow!(
            "total drag duration ({explicit_sum} ms) exceeds maximum {MAX_DRAG_DURATION_MS} ms"
        ));
    }
    if unspecified.is_empty() {
        if let Some(global) = global_duration_ms
            && explicit_sum != u64::from(global)
        {
            return Err(anyhow!(
                "explicit per-point durations sum to {explicit_sum} ms, which conflicts with \
                 duration_ms={global} ms"
            ));
        }
        return Ok(durations);
    }

    let remaining = match global_duration_ms {
        Some(global) => u64::from(global).checked_sub(explicit_sum).ok_or_else(|| {
            anyhow!(
                "explicit per-point durations ({explicit_sum} ms) exceed duration_ms={global} ms"
            )
        })?,
        None => {
            let budget = u64::from(DEFAULT_DRAG_DURATION_MS);
            if explicit_sum + budget > u64::from(MAX_DRAG_DURATION_MS) {
                return Err(anyhow!(
                    "total drag duration ({} ms) exceeds maximum {MAX_DRAG_DURATION_MS} ms",
                    explicit_sum + budget
                ));
            }
            budget
        }
    };
    if remaining == 0 {
        return Ok(durations);
    }

    let lengths: Vec<f64> = unspecified
        .iter()
        .map(|&i| {
            let (a, b) = (waypoints[i], waypoints[i + 1]);
            ((i64::from(b.x) - i64::from(a.x)) as f64)
                .hypot((i64::from(b.y) - i64::from(a.y)) as f64)
        })
        .collect();
    let total_len: f64 = lengths.iter().sum();
    let mut allocated = 0u64;
    for (pos, &seg_idx) in unspecified.iter().enumerate() {
        let share = if pos + 1 == unspecified.len() {
            remaining - allocated
        } else if total_len > 0.0 {
            ((remaining as f64) * (lengths[pos] / total_len)).round() as u64
        } else {
            remaining / unspecified.len() as u64
        }
        .min(remaining - allocated);
        durations[seg_idx] = share as u32;
        allocated += share;
    }
    Ok(durations)
}

fn plan_drag_points(from: (i32, i32), to: (i32, i32), duration_ms: u32) -> Vec<(i32, i32)> {
    if from == to {
        return Vec::new();
    }
    if duration_ms == 0 {
        return vec![to];
    }
    let steps = (duration_ms / DRAG_STEP_INTERVAL_MS).max(2);
    let dx = (i64::from(to.0) - i64::from(from.0)) as f64;
    let dy = (i64::from(to.1) - i64::from(from.1)) as f64;
    let mut points = Vec::with_capacity(steps as usize);
    for step in 1..steps {
        let t = f64::from(step) / f64::from(steps);
        let x = (f64::from(from.0) + dx * t).round() as i32;
        let y = (f64::from(from.1) + dy * t).round() as i32;
        points.push((x, y));
    }
    points.push(to);
    points
}

fn click_with<P: PointerSink>(
    pointer: &mut P,
    target: Option<(i32, i32)>,
    button: &str,
    double: bool,
    is_cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let code = pointer_button_code(button)?;
    if let Some((x, y)) = target {
        pointer.validate_position(x, y)?;
    }
    if is_cancelled() {
        return Err(anyhow!("mouse click was cancelled"));
    }
    if let Some((x, y)) = target {
        pointer.move_to(x, y)?;
    }
    let clicks = if double { 2 } else { 1 };
    for index in 0..clicks {
        if index > 0 {
            sleep_cancellable(Instant::now() + DOUBLE_CLICK_GAP, is_cancelled)?;
        }
        let held = HeldButton::press(pointer, code)?;
        let res = held.release();
        if res.is_err() {
            let disconnected = pointer.is_disconnected();
            return annotate_pointer_disconnect(res, disconnected);
        }
    }
    Ok(())
}

fn drag_path_prepared<P: PointerSink>(
    pointer: &mut P,
    waypoints: &[DragWaypoint],
    segment_durations: &[u32],
    button: &str,
    is_cancelled: &impl Fn() -> bool,
    check_target: &impl Fn(i32, i32) -> Result<()>,
) -> Result<()> {
    let code = pointer_button_code(button)?;
    if is_cancelled() {
        return Err(anyhow!("mouse drag was cancelled"));
    }
    let held = HeldButton::press(pointer, code)?;
    let mut last_target_check = Instant::now();

    let stroke = (|| -> Result<()> {
        for (seg_idx, &seg_duration_ms) in segment_durations.iter().enumerate() {
            let from = (waypoints[seg_idx].x, waypoints[seg_idx].y);
            let to = (waypoints[seg_idx + 1].x, waypoints[seg_idx + 1].y);
            let points = plan_drag_points(from, to, seg_duration_ms);

            if seg_duration_ms == 0 {
                for (x, y) in points {
                    if is_cancelled() {
                        return Err(anyhow!("mouse drag was cancelled"));
                    }
                    held.pointer.move_to(x, y)?;
                }
            } else {
                let started = Instant::now();
                let total = Duration::from_millis(u64::from(seg_duration_ms));
                if points.is_empty() {
                    // Duplicate waypoint dwell: still check target periodically.
                    while Instant::now() < started + total {
                        let next_slice =
                            (Instant::now() + TARGET_CHECK_INTERVAL).min(started + total);
                        sleep_cancellable(next_slice, is_cancelled)?;
                        if last_target_check.elapsed() >= TARGET_CHECK_INTERVAL {
                            check_target(to.0, to.1)?;
                            last_target_check = Instant::now();
                        }
                    }
                } else {
                    let step_count = points.len() as f64;
                    for (index, (x, y)) in points.into_iter().enumerate() {
                        let deadline = started + total.mul_f64((index as f64 + 1.0) / step_count);
                        sleep_cancellable(deadline, is_cancelled)?;
                        if last_target_check.elapsed() >= TARGET_CHECK_INTERVAL {
                            check_target(x, y)?;
                            last_target_check = Instant::now();
                        }
                        held.pointer.move_to(x, y)?;
                    }
                }
            }
            check_target(to.0, to.1)?;
            last_target_check = Instant::now();
        }
        Ok(())
    })();

    match stroke {
        Ok(()) => {
            let res = held.release();
            let disconnected = pointer.is_disconnected();
            annotate_pointer_disconnect(res, disconnected)
        }
        Err(err) => {
            drop(held);
            let disconnected = pointer.is_disconnected();
            annotate_pointer_disconnect(Err(err), disconnected)?;
            unreachable!();
        }
    }
}

#[cfg(test)]
fn drag_path_with<P: PointerSink>(
    pointer: &mut P,
    waypoints: &[DragWaypoint],
    segment_durations: &[u32],
    button: &str,
    is_cancelled: &impl Fn() -> bool,
    check_target: &impl Fn(i32, i32) -> Result<()>,
) -> Result<()> {
    pointer_button_code(button)?;
    for wp in waypoints {
        pointer.validate_position(wp.x, wp.y)?;
    }
    if is_cancelled() {
        return Err(anyhow!("mouse drag was cancelled"));
    }
    check_target(waypoints[0].x, waypoints[0].y)?;
    pointer.move_to(waypoints[0].x, waypoints[0].y)?;
    drag_path_prepared(
        pointer,
        waypoints,
        segment_durations,
        button,
        is_cancelled,
        check_target,
    )
}

pub(crate) fn move_pointer_unlocked(
    x: i32,
    y: i32,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: &impl Fn() -> bool,
) -> Result<()> {
    with_wayland_pointer_unlocked(|pointer| {
        pointer.validate_position(x, y)?;
        crate::keyboard::with_held_keys_unlocked(held_keys, is_cancelled, || pointer.move_to(x, y))
    })
}

pub fn move_pointer(
    x: i32,
    y: i32,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: impl Fn() -> bool,
) -> Result<()> {
    let session = crate::session::current();
    let _input_guard = session.input_lock.acquire(&is_cancelled)?;
    move_pointer_unlocked(x, y, held_keys, &is_cancelled)
}

pub(crate) fn click_at_unlocked(
    target: Option<(i32, i32)>,
    button: &str,
    double: bool,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: &impl Fn() -> bool,
) -> Result<()> {
    pointer_button_code(button)?;
    with_wayland_pointer_unlocked(|pointer| {
        if let Some((x, y)) = target {
            pointer.validate_position(x, y)?;
            pointer.move_to(x, y)?;
        }
        crate::keyboard::with_held_keys_unlocked(held_keys, is_cancelled, || {
            click_with(pointer, None, button, double, is_cancelled)
        })
    })
}

pub fn click_at(
    target: Option<(i32, i32)>,
    button: &str,
    double: bool,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: impl Fn() -> bool,
) -> Result<()> {
    pointer_button_code(button)?;
    let session = crate::session::current();
    let _input_guard = session.input_lock.acquire(&is_cancelled)?;
    click_at_unlocked(target, button, double, held_keys, &is_cancelled)
}

const SCROLL_ENTER_SETTLE: Duration = Duration::from_millis(30);

pub(crate) fn scroll_at_unlocked(
    target: Option<(i32, i32)>,
    direction: &str,
    amount: i32,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: &impl Fn() -> bool,
) -> Result<()> {
    with_wayland_pointer_unlocked(|pointer| {
        if let Some((x, y)) = target {
            pointer.validate_position(x, y)?;
            pointer.move_to(x, y)?;
            // Compatibility measure: give Wayland clients (such as Krita's KisInputManager)
            // a brief moment to process wl_pointer.enter/motion+frame before wheel events.
            sleep_cancellable(Instant::now() + SCROLL_ENTER_SETTLE, is_cancelled)?;
        }
        crate::keyboard::with_held_keys_unlocked(held_keys, is_cancelled, || {
            pointer.scroll(direction, amount)
        })
    })
}

pub fn scroll_at(
    target: Option<(i32, i32)>,
    direction: &str,
    amount: i32,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: impl Fn() -> bool,
) -> Result<()> {
    let session = crate::session::current();
    let _input_guard = session.input_lock.acquire(&is_cancelled)?;
    scroll_at_unlocked(target, direction, amount, held_keys, &is_cancelled)
}

pub(crate) fn drag_path_unlocked(
    waypoints: &[DragWaypoint],
    global_duration_ms: Option<u32>,
    button: &str,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: &impl Fn() -> bool,
    check_target: &impl Fn(i32, i32) -> Result<()>,
) -> Result<()> {
    pointer_button_code(button)?;
    let segment_durations = resolve_segment_durations(waypoints, global_duration_ms)?;
    with_wayland_pointer_unlocked(|pointer| {
        for wp in waypoints {
            pointer.validate_position(wp.x, wp.y)?;
        }
        if is_cancelled() {
            return Err(anyhow!("mouse drag was cancelled"));
        }
        check_target(waypoints[0].x, waypoints[0].y)?;
        pointer.move_to(waypoints[0].x, waypoints[0].y)?;
        crate::keyboard::with_held_keys_unlocked(held_keys, is_cancelled, || {
            drag_path_prepared(
                pointer,
                waypoints,
                &segment_durations,
                button,
                is_cancelled,
                check_target,
            )
        })
    })
}

pub fn drag_path(
    waypoints: &[DragWaypoint],
    global_duration_ms: Option<u32>,
    button: &str,
    held_keys: &crate::keyboard::HeldKeys,
    is_cancelled: impl Fn() -> bool,
    check_target: impl Fn(i32, i32) -> Result<()>,
) -> Result<()> {
    pointer_button_code(button)?;
    resolve_segment_durations(waypoints, global_duration_ms)?;
    let session = crate::session::current();
    let _input_guard = session.input_lock.acquire(&is_cancelled)?;
    drag_path_unlocked(
        waypoints,
        global_duration_ms,
        button,
        held_keys,
        &is_cancelled,
        &check_target,
    )
}

pub use crate::keyboard::{press_keys, type_text};

pub fn clipboard_read() -> Result<String> {
    let (mut reader, _) = paste::get_contents(
        ClipboardType::Regular,
        Seat::Unspecified,
        PasteMimeType::Text,
    )
    .map_err(describe_paste_failure)?;
    let mut contents = Vec::new();
    reader
        .read_to_end(&mut contents)
        .context("could not read the clipboard contents")?;
    String::from_utf8(contents).map_err(|_| anyhow!("the clipboard text is not valid UTF-8"))
}

fn describe_paste_failure(error: paste::Error) -> anyhow::Error {
    match error {
        paste::Error::ClipboardEmpty => anyhow!("the clipboard is empty"),
        paste::Error::NoMimeType => anyhow!("the clipboard holds no text"),
        other => anyhow!("could not read the clipboard: {other}"),
    }
}

pub fn clipboard_write(text: &str) -> Result<()> {
    copy::Options::new()
        .copy(
            copy::Source::Bytes(text.as_bytes().into()),
            copy::MimeType::Text,
        )
        .map_err(|error| anyhow!("could not write the clipboard: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopLayout, DragWaypoint, InputLock, MAX_DRAG_DURATION_MS, MAX_DRAG_POINTS, PointerSink,
        click_with, drag_path_with, plan_drag_points, resolve_segment_durations,
        with_cached_pointer,
    };
    use anyhow::{Result, anyhow};
    use serde_json::json;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use wayland_client::protocol::wl_pointer::ButtonState;

    #[derive(Debug, PartialEq, Eq)]
    enum PointerEvent {
        Move(i32, i32),
        Press(u32),
        Release(u32),
        Scroll(String, i32),
    }

    #[derive(Default)]
    struct FakePointer {
        events: Vec<PointerEvent>,
        fail_on_move: Option<usize>,
        panic_on_move: Option<usize>,
        disconnect_on_move: Option<usize>,
        move_count: usize,
        disconnected: bool,
    }

    impl FakePointer {
        fn new() -> Self {
            Self::default()
        }
    }

    impl PointerSink for FakePointer {
        fn validate_position(&self, x: i32, y: i32) -> Result<()> {
            if x < 0 || y < 0 {
                return Err(anyhow!("out of bounds"));
            }
            Ok(())
        }

        fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
            self.move_count += 1;
            if self.panic_on_move == Some(self.move_count) {
                panic!("simulated move panic");
            }
            if self.disconnect_on_move == Some(self.move_count) {
                self.disconnected = true;
                return Err(anyhow!("broken Wayland pipe"));
            }
            if self.fail_on_move == Some(self.move_count) {
                return Err(anyhow!("move failed"));
            }
            self.events.push(PointerEvent::Move(x, y));
            Ok(())
        }

        fn button(&mut self, code: u32, state: ButtonState) -> Result<()> {
            self.events.push(match state {
                ButtonState::Pressed => PointerEvent::Press(code),
                ButtonState::Released => PointerEvent::Release(code),
                _ => unreachable!(),
            });
            if self.disconnected {
                return Err(anyhow!("broken Wayland pipe"));
            }
            Ok(())
        }

        fn scroll(&mut self, direction: &str, amount: i32) -> Result<()> {
            super::resolve_scroll_axis(direction, amount)?;
            self.events
                .push(PointerEvent::Scroll(direction.to_owned(), amount));
            Ok(())
        }

        fn is_disconnected(&self) -> bool {
            self.disconnected
        }
    }

    #[test]
    fn absolute_pointer_extent_spans_all_enabled_outputs() {
        let outputs = json!([
            {"enabled":true,"position":{"x":0,"y":0},"logical_size":{"width":1920,"height":1080}},
            {"enabled":true,"position":{"x":1920,"y":0},"logical_size":{"width":1920,"height":1080}},
            {"enabled":false,"position":{"x":3840,"y":0},"logical_size":{"width":1920,"height":1080}}
        ]);
        let layout = DesktopLayout::from_outputs(outputs.as_array().unwrap()).unwrap();
        assert_eq!((layout.width, layout.height), (3840, 1080));
        assert_eq!(layout.absolute_position(2000, 100).unwrap(), (2000, 100));
    }

    #[test]
    fn absolute_pointer_coordinates_account_for_negative_output_origins() {
        let outputs = json!([
            {"enabled":true,"position":{"x":-1280,"y":-200},"logical_size":{"width":1280,"height":1024}},
            {"enabled":true,"position":{"x":0,"y":0},"logical_size":{"width":1920,"height":1080}}
        ]);
        let layout = DesktopLayout::from_outputs(outputs.as_array().unwrap()).unwrap();
        assert_eq!((layout.origin_x, layout.origin_y), (-1280, -200));
        assert_eq!((layout.width, layout.height), (3200, 1280));
        assert_eq!(layout.absolute_position(-1280, -200).unwrap(), (0, 0));
        assert_eq!(layout.absolute_position(0, 0).unwrap(), (1280, 200));
    }

    #[test]
    fn absolute_pointer_rejects_positions_outside_desktop_layout() {
        let layout = DesktopLayout {
            origin_x: 0,
            origin_y: 0,
            width: 3840,
            height: 1080,
        };
        assert!(layout.absolute_position(-1, 0).is_err());
        assert!(layout.absolute_position(3840, 0).is_err());
        assert!(layout.absolute_position(0, 1080).is_err());
    }

    fn wp(x: i32, y: i32) -> DragWaypoint {
        DragWaypoint {
            x,
            y,
            duration_ms: None,
        }
    }

    #[test]
    fn smooth_drag_planning_duration_and_cleanup_on_error_cancel_and_panic() {
        assert!(plan_drag_points((10, 10), (10, 10), 250).is_empty());
        assert_eq!(plan_drag_points((0, 0), (100, 50), 0), vec![(100, 50)]);
        let pts = plan_drag_points((0, 0), (100, 200), 80);
        assert_eq!(
            (pts.len(), pts.first(), pts.last()),
            (10, Some(&(10, 20)), Some(&(100, 200)))
        );
        assert!(pts.windows(2).all(|p| p[1].0 >= p[0].0 && p[1].1 >= p[0].1));

        let mut p = FakePointer::new();
        let started = Instant::now();
        drag_path_with(
            &mut p,
            &[wp(10, 20), wp(110, 120)],
            &[64],
            "left",
            &|| false,
            &|_, _| Ok(()),
        )
        .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(
            (p.events.first(), p.events.get(1), p.events.last()),
            (
                Some(&PointerEvent::Move(10, 20)),
                Some(&PointerEvent::Press(0x110)),
                Some(&PointerEvent::Release(0x110))
            )
        );
        assert!(
            p.events.len() >= 11 && p.events[p.events.len() - 2] == PointerEvent::Move(110, 120)
        );

        assert!(
            resolve_segment_durations(&[wp(0, 0), wp(50, 50)], Some(MAX_DRAG_DURATION_MS + 1))
                .unwrap_err()
                .to_string()
                .contains("duration_ms")
        );

        // Mid-stroke error releases button.
        let mut p_err = FakePointer {
            fail_on_move: Some(3),
            ..Default::default()
        };
        assert!(
            drag_path_with(
                &mut p_err,
                &[wp(0, 0), wp(100, 100)],
                &[40],
                "left",
                &|| false,
                &|_, _| Ok(())
            )
            .unwrap_err()
            .to_string()
            .contains("move failed")
        );
        assert_eq!(
            (p_err.events.get(1), p_err.events.last()),
            (
                Some(&PointerEvent::Press(0x110)),
                Some(&PointerEvent::Release(0x110))
            )
        );

        // Mid-stroke cancellation stops early and releases button.
        let mut p_cancel = FakePointer::new();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            flag.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        assert!(
            drag_path_with(
                &mut p_cancel,
                &[wp(0, 0), wp(200, 200)],
                &[500],
                "left",
                &|| cancelled.load(Ordering::SeqCst),
                &|_, _| Ok(())
            )
            .unwrap_err()
            .to_string()
            .contains("cancelled")
        );
        trigger.join().unwrap();
        assert!(t0.elapsed() < Duration::from_millis(200));
        assert_eq!(
            (p_cancel.events.get(1), p_cancel.events.last()),
            (
                Some(&PointerEvent::Press(0x110)),
                Some(&PointerEvent::Release(0x110))
            )
        );

        // Panic releases button via Drop.
        let mut p_panic = FakePointer {
            panic_on_move: Some(2),
            ..Default::default()
        };
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = drag_path_with(
                    &mut p_panic,
                    &[wp(0, 0), wp(100, 100)],
                    &[40],
                    "left",
                    &|| false,
                    &|_, _| Ok(()),
                );
            }))
            .is_err()
        );
        assert_eq!(
            (p_panic.events.get(1), p_panic.events.last()),
            (
                Some(&PointerEvent::Press(0x110)),
                Some(&PointerEvent::Release(0x110))
            )
        );

        // Click + scroll axis validation.
        let mut p_click = FakePointer::new();
        click_with(&mut p_click, Some((30, 40)), "right", false, &|| false).unwrap();
        assert_eq!(
            p_click.events,
            vec![
                PointerEvent::Move(30, 40),
                PointerEvent::Press(0x111),
                PointerEvent::Release(0x111)
            ]
        );
        use super::{resolve_scroll_axis, wl_pointer};
        assert_eq!(
            resolve_scroll_axis("down", 3).unwrap(),
            (wl_pointer::Axis::VerticalScroll, 3)
        );
        assert_eq!(
            resolve_scroll_axis("up", 2).unwrap(),
            (wl_pointer::Axis::VerticalScroll, -2)
        );
        assert_eq!(
            resolve_scroll_axis("right", 4).unwrap(),
            (wl_pointer::Axis::HorizontalScroll, 4)
        );
        assert_eq!(
            resolve_scroll_axis("left", 1).unwrap(),
            (wl_pointer::Axis::HorizontalScroll, -1)
        );
        assert!(
            resolve_scroll_axis("down", 0).is_err()
                && resolve_scroll_axis("up", -2).is_err()
                && resolve_scroll_axis("diagonal", 1).is_err()
        );
    }

    #[test]
    fn disconnected_pointer_reports_unconfirmed_release_and_reconnects_on_next_call() {
        let slot: Mutex<Option<FakePointer>> = Mutex::new(None);
        let connects = AtomicUsize::new(0);
        let err = with_cached_pointer(
            &slot,
            || {
                connects.fetch_add(1, Ordering::SeqCst);
                Ok(FakePointer {
                    disconnect_on_move: Some(2),
                    ..Default::default()
                })
            },
            |p| {
                drag_path_with(
                    p,
                    &[wp(0, 0), wp(100, 100)],
                    &[24],
                    "left",
                    &|| false,
                    &|_, _| Ok(()),
                )
            },
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("broken Wayland pipe")
                && err.to_string().contains("could not be confirmed")
        );
        assert!(slot.lock().unwrap().is_none());

        with_cached_pointer(
            &slot,
            || {
                connects.fetch_add(1, Ordering::SeqCst);
                Ok(FakePointer::new())
            },
            |p| {
                drag_path_with(
                    p,
                    &[wp(0, 0), wp(40, 40)],
                    &[0],
                    "left",
                    &|| false,
                    &|_, _| Ok(()),
                )
            },
        )
        .unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 2);
        assert!(slot.lock().unwrap().is_some());
    }

    #[test]
    fn multipoint_durations_traversal_target_abort_and_prepared_path_work() {
        assert_eq!(
            resolve_segment_durations(&[wp(0, 0), wp(100, 0), wp(100, 300)], Some(400)).unwrap(),
            vec![100, 300]
        );
        assert_eq!(
            resolve_segment_durations(
                &[
                    wp(0, 0),
                    DragWaypoint {
                        x: 100,
                        y: 0,
                        duration_ms: Some(150)
                    },
                    wp(200, 0),
                    wp(400, 0)
                ],
                Some(450)
            )
            .unwrap(),
            vec![150, 100, 200]
        );
        assert_eq!(
            resolve_segment_durations(&[wp(50, 50), wp(50, 50), wp(50, 50)], Some(100)).unwrap(),
            vec![50, 50]
        );
        assert!(
            resolve_segment_durations(
                &[
                    DragWaypoint {
                        x: 0,
                        y: 0,
                        duration_ms: Some(10)
                    },
                    wp(10, 10)
                ],
                None
            )
            .is_err()
        );
        assert!(
            resolve_segment_durations(
                &[
                    wp(0, 0),
                    DragWaypoint {
                        x: 10,
                        y: 10,
                        duration_ms: Some(200)
                    },
                    wp(20, 20)
                ],
                Some(100)
            )
            .is_err()
        );
        assert!(resolve_segment_durations(&vec![wp(0, 0); MAX_DRAG_POINTS + 1], None).is_err());

        let mut p = FakePointer::new();
        let path = [wp(0, 0), wp(100, 0), wp(100, 0), wp(100, 100)];
        drag_path_with(
            &mut p,
            &path,
            &resolve_segment_durations(&path, Some(60)).unwrap(),
            "left",
            &|| false,
            &|_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(
            p.events
                .iter()
                .filter(|e| matches!(e, PointerEvent::Press(_)))
                .count(),
            1
        );
        assert_eq!(
            p.events
                .iter()
                .filter(|e| matches!(e, PointerEvent::Release(_)))
                .count(),
            1
        );
        assert!(
            p.events.contains(&PointerEvent::Move(100, 0))
                && p.events.contains(&PointerEvent::Move(100, 100))
        );

        let mut p2 = FakePointer::new();
        assert!(
            drag_path_with(
                &mut p2,
                &[wp(0, 0), wp(100, 0), wp(200, 0)],
                &[24, 24],
                "left",
                &|| false,
                &|x, _| if x >= 100 {
                    Err(anyhow!("target window occluded"))
                } else {
                    Ok(())
                }
            )
            .unwrap_err()
            .to_string()
            .contains("target window occluded")
        );
        assert_eq!(
            (p2.events.get(1), p2.events.last()),
            (
                Some(&PointerEvent::Press(0x110)),
                Some(&PointerEvent::Release(0x110))
            )
        );

        let mut p3 = FakePointer::new();
        let checked = Mutex::new(Vec::new());
        super::drag_path_prepared(
            &mut p3,
            &[wp(10, 20), wp(110, 20)],
            &[0],
            "left",
            &|| false,
            &|x, y| {
                checked.lock().unwrap().push((x, y));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            p3.events,
            vec![
                PointerEvent::Press(0x110),
                PointerEvent::Move(110, 20),
                PointerEvent::Release(0x110)
            ]
        );
        assert_eq!(*checked.lock().unwrap(), vec![(110, 20)]);
    }

    #[test]
    fn input_lock_serializes_concurrent_waiters_and_honors_cancellation() {
        let lock = Arc::new(InputLock::new());
        let first_guard = lock.acquire(&|| false).unwrap();
        let (w_lock, cancelled) = (Arc::clone(&lock), Arc::new(AtomicBool::new(false)));
        let w_cancel = Arc::clone(&cancelled);
        let waiter = std::thread::spawn(move || {
            w_lock
                .acquire(&|| w_cancel.load(Ordering::SeqCst))
                .map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(20));
        cancelled.store(true, Ordering::SeqCst);
        assert!(
            waiter
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled while waiting")
        );
        drop(first_guard);
        assert!(lock.acquire(&|| false).is_ok());

        let active = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (l, a) = (Arc::clone(&lock), Arc::clone(&active));
                std::thread::spawn(move || {
                    let _g = l.acquire(&|| false).unwrap();
                    assert_eq!(a.fetch_add(1, Ordering::SeqCst), 0);
                    std::thread::sleep(Duration::from_millis(5));
                    a.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    }
}

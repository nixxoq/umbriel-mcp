use crate::placement::OnScreen;
use crate::window_capture::NativeCapture;
use anyhow::{Context, Result, anyhow};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat};
use std::io::{Cursor, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_MAX_WIDTH: u32 = 1024;
const JPEG_QUALITY: u8 = 80;
const MINIMUM_WORD_COLUMNS: usize = 12;
const WORD_GAP_LIMIT_IN_LINE_HEIGHTS: f32 = 1.2;
const FINGERPRINT_WIDTH: u32 = 256;
const PIXEL_DIFFERENCE_THAT_COUNTS: u8 = 24;
const CHANGED_PIXEL_SHARE: f64 = 0.0005;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: i64,
    pub y: i64,
    pub width: u32,
    pub height: u32,
}

impl Region {
    fn geometry(&self) -> String {
        format!("{},{} {}x{}", self.x, self.y, self.width, self.height)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Area {
    WholeScreen,
    Output(String),
    Window(String),
    Region(Region),
}

impl Area {
    pub fn from_choice(
        output: Option<String>,
        window_id: Option<String>,
        region: Option<Region>,
    ) -> Result<Self> {
        match (output, window_id, region) {
            (None, None, None) => Ok(Area::WholeScreen),
            (Some(name), None, None) => Ok(Area::Output(name)),
            (None, Some(id), None) => Ok(Area::Window(id)),
            (None, None, Some(region)) if region.width == 0 || region.height == 0 => {
                Err(anyhow!("a region needs a width and height above 0"))
            }
            (None, None, Some(region)) => Ok(Area::Region(region)),
            _ => Err(anyhow!(
                "give only one of output, window_id or region; they each choose what to capture"
            )),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Area::WholeScreen => "screen".to_owned(),
            Area::Output(name) => format!("output {name}"),
            Area::Window(id) => format!("window {id}"),
            Area::Region(region) => format!("region {}", region.geometry()),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Area::WholeScreen => "the whole screen".to_owned(),
            Area::Output(name) => format!("monitor {name}"),
            Area::Window(id) => format!("window {id}"),
            Area::Region(region) => format!("the region {}", region.geometry()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fingerprint {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Fingerprint {
    fn of(image: &DynamicImage) -> Self {
        let height = ((image.height() as f64 * FINGERPRINT_WIDTH as f64)
            / image.width().max(1) as f64)
            .round()
            .max(1.0) as u32;
        let small = image.thumbnail_exact(FINGERPRINT_WIDTH, height).to_luma8();
        Self {
            width: small.width(),
            height: small.height(),
            pixels: small.into_raw(),
        }
    }

    pub fn differs_from(&self, other: &Fingerprint) -> bool {
        if (self.width, self.height) != (other.width, other.height) {
            return true;
        }
        let changed = self
            .pixels
            .iter()
            .zip(&other.pixels)
            .filter(|(a, b)| a.abs_diff(**b) >= PIXEL_DIFFERENCE_THAT_COUNTS)
            .count();
        changed as f64 / self.pixels.len().max(1) as f64 > CHANGED_PIXEL_SHARE
    }
}

pub fn clock_time(moment: SystemTime) -> String {
    let since_epoch = moment.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds_today = since_epoch.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03} UTC",
        seconds_today / 3600,
        seconds_today / 60 % 60,
        seconds_today % 60,
        since_epoch.subsec_millis()
    )
}

pub struct Capture {
    decoded: DynamicImage,
    pub native_png: Vec<u8>,
    pub native_width: u32,
    pub native_height: u32,
    pub encoded_width: u32,
    pub encoded_height: u32,
    pub origin_x: i64,
    pub origin_y: i64,
    pub shown_on_screen: bool,
    pub captured_at: SystemTime,
    pub window_title: Option<String>,
    pub fingerprint: Fingerprint,
    pub notes: Vec<String>,
    pub captured_by: &'static str,
    pub screen_width: u32,
    pub screen_height: u32,
}

impl Capture {
    pub fn from_png(png: &[u8], origin: (i64, i64), max_width: u32) -> Result<Self> {
        let decoded = image::load_from_memory(png).context("could not decode the screenshot")?;
        let native_width = decoded.width();
        let native_height = decoded.height();
        let fingerprint = Fingerprint::of(&decoded);
        let (encoded_width, encoded_height) = if native_width > max_width && max_width > 0 {
            let height =
                (native_height as f64 * max_width as f64 / native_width as f64).round() as u32;
            (max_width, height.max(1))
        } else {
            (native_width, native_height)
        };

        Ok(Self {
            decoded,
            native_png: png.to_vec(),
            native_width,
            native_height,
            encoded_width,
            encoded_height,
            origin_x: origin.0,
            origin_y: origin.1,
            shown_on_screen: true,
            captured_at: SystemTime::now(),
            window_title: None,
            fingerprint,
            notes: Vec::new(),
            captured_by: "grim",
            screen_width: native_width,
            screen_height: native_height,
        })
    }

    pub fn jpeg(&self) -> Result<Vec<u8>> {
        let scaled = if (self.encoded_width, self.encoded_height)
            == (self.native_width, self.native_height)
        {
            self.decoded.clone()
        } else {
            self.decoded.resize_exact(
                self.encoded_width,
                self.encoded_height,
                FilterType::Lanczos3,
            )
        };
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut Cursor::new(&mut jpeg), JPEG_QUALITY)
            .encode_image(&scaled)?;
        Ok(jpeg)
    }

    pub fn coordinate_note(&self) -> String {
        let factor_x = self.screen_width as f64 / self.encoded_width.max(1) as f64;
        let factor_y = self.screen_height as f64 / self.encoded_height.max(1) as f64;
        let density =
            if (self.native_width, self.native_height) == (self.screen_width, self.screen_height) {
                String::new()
            } else {
                format!(
                    " It was captured at {}x{} pixels because the monitor is scaled.",
                    self.native_width, self.native_height
                )
            };
        let visibility: String = self.notes.iter().map(|note| format!(" {note}")).collect();
        format!(
            "Image is {}x{} covering a {}x{} screen area whose top-left is absolute ({}, {}). \
             To convert: screen_x = image_x * {:.4} + {}, screen_y = image_y * {:.4} + {}. \
             Captured at {}.{density}{visibility}",
            self.encoded_width,
            self.encoded_height,
            self.screen_width,
            self.screen_height,
            self.origin_x,
            self.origin_y,
            factor_x,
            self.origin_x,
            factor_y,
            self.origin_y,
            clock_time(self.captured_at)
        )
    }

    pub fn covering_screen_area(mut self, width: i64, height: i64) -> Self {
        if width > 0 && height > 0 {
            self.screen_width = width as u32;
            self.screen_height = height as u32;
        }
        self
    }

    pub fn screen_point(&self, native_x: u32, native_y: u32) -> (i64, i64) {
        let scale = |value: u32, screen: u32, native: u32| {
            (value as f64 * screen as f64 / native.max(1) as f64).round() as i64
        };
        (
            scale(native_x, self.screen_width, self.native_width) + self.origin_x,
            scale(native_y, self.screen_height, self.native_height) + self.origin_y,
        )
    }

    pub fn native_point(&self, screen_x: i64, screen_y: i64) -> Result<(u32, u32)> {
        if self.native_width == 0 || self.native_height == 0 {
            return Err(anyhow!("captured image is empty"));
        }
        let local_x = screen_x - self.origin_x;
        let local_y = screen_y - self.origin_y;
        if local_x < 0
            || local_y < 0
            || local_x >= i64::from(self.screen_width)
            || local_y >= i64::from(self.screen_height)
        {
            return Err(anyhow!(
                "point ({screen_x}, {screen_y}) is outside the captured {}x{} area at ({}, {})",
                self.screen_width,
                self.screen_height,
                self.origin_x,
                self.origin_y
            ));
        }
        let map_axis = |local: i64, screen: u32, native: u32| -> u32 {
            let scaled = ((local as f64 + 0.5) * f64::from(native)) / f64::from(screen.max(1));
            (scaled.floor() as i64).clamp(0, i64::from(native.saturating_sub(1))) as u32
        };
        Ok((
            map_axis(local_x, self.screen_width, self.native_width),
            map_axis(local_y, self.screen_height, self.native_height),
        ))
    }

    pub fn sample_pixel(
        &self,
        screen_x: i64,
        screen_y: i64,
        sample_size: u32,
    ) -> Result<PixelSample> {
        let sample_size = validate_sample_size(sample_size)?;
        let (native_x, native_y) = self.native_point(screen_x, screen_y)?;
        let radius = i64::from(sample_size / 2);
        let max_x = i64::from(self.native_width.saturating_sub(1));
        let max_y = i64::from(self.native_height.saturating_sub(1));
        let x_start = (i64::from(native_x) - radius).max(0);
        let x_end = (i64::from(native_x) + radius).min(max_x);
        let y_start = (i64::from(native_y) - radius).max(0);
        let y_end = (i64::from(native_y) + radius).min(max_y);

        let (mut sum_r, mut sum_g, mut sum_b, mut sum_a) = (0u64, 0u64, 0u64, 0u64);
        let mut count = 0u64;
        for py in y_start..=y_end {
            for px in x_start..=x_end {
                let [r, g, b, a] = self.decoded.get_pixel(px as u32, py as u32).0;
                sum_r += u64::from(r);
                sum_g += u64::from(g);
                sum_b += u64::from(b);
                sum_a += u64::from(a);
                count += 1;
            }
        }
        let avg = |sum: u64| -> u8 { ((sum + count / 2) / count.max(1)) as u8 };
        let (r, g, b, a) = (avg(sum_r), avg(sum_g), avg(sum_b), avg(sum_a));
        Ok(PixelSample {
            r,
            g,
            b,
            a,
            hex: format!("#{r:02X}{g:02X}{b:02X}"),
            hexa: format!("#{r:02X}{g:02X}{b:02X}{a:02X}"),
            native_x,
            native_y,
            sample_size,
            actual_samples: count as u32,
        })
    }

    pub fn read_text_cancellable(
        &self,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<String> {
        read_text_from_image(&self.decoded, is_cancelled)
    }

    pub fn find_text_cancellable(
        &self,
        needle: &str,
        exact: bool,
        is_cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<TextMatch>> {
        let words = run_ocr_words_from_image(&self.decoded, is_cancelled)?;
        Ok(matches_in_words(words, needle, exact))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PixelSample {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
    pub hex: String,
    pub hexa: String,
    pub native_x: u32,
    pub native_y: u32,
    pub sample_size: u32,
    pub actual_samples: u32,
}

pub fn validate_sample_size(sample_size: u32) -> Result<u32> {
    match sample_size {
        1 | 3 | 5 => Ok(sample_size),
        other => Err(anyhow!("sample_size must be 1, 3 or 5, not {other}")),
    }
}

pub fn minimal_pixel_region(
    output: crate::placement::Rect,
    screen_x: i64,
    screen_y: i64,
    sample_size: u32,
) -> Result<Region> {
    let sample_size = validate_sample_size(sample_size)?;
    if !output.contains_point(screen_x, screen_y) {
        return Err(anyhow!(
            "point ({screen_x}, {screen_y}) is outside output {}x{} at ({}, {})",
            output.width,
            output.height,
            output.x,
            output.y
        ));
    }
    let pad = i64::from(sample_size / 2);
    let left = (screen_x - pad).max(output.x);
    let top = (screen_y - pad).max(output.y);
    let right = (screen_x + pad + 1).min(output.x + output.width);
    let bottom = (screen_y + pad + 1).min(output.y + output.height);
    Ok(Region {
        x: left,
        y: top,
        width: u32::try_from(right - left).unwrap_or(1).max(1),
        height: u32::try_from(bottom - top).unwrap_or(1).max(1),
    })
}

struct ProcessOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn run_process_cancellable(
    mut cmd: Command,
    label: &str,
    stdin_bytes: Option<&[u8]>,
    deadline: Option<Instant>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<ProcessOutput> {
    if is_cancelled() {
        return Err(anyhow!("{label} was cancelled"));
    }
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        return Err(anyhow!("{label} timed out"));
    }
    cmd.stdin(if stdin_bytes.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|cause| anyhow!("cannot run {label}: {cause}"))?;
    let writer = stdin_bytes.map(|bytes| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let owned = bytes.to_vec();
        std::thread::spawn(move || stdin.write_all(&owned))
    });
    let spawn_read = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            buf
        })
    };
    let out_reader = spawn_read(Box::new(child.stdout.take().context("no stdout")?));
    let err_reader = spawn_read(Box::new(child.stderr.take().context("no stderr")?));

    let status = loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("could not wait for {label}"))?
        {
            break status;
        }
        let abort = if is_cancelled() {
            Some(anyhow!("{label} was cancelled"))
        } else if deadline.is_some_and(|limit| Instant::now() >= limit) {
            Some(anyhow!("{label} timed out"))
        } else {
            None
        };
        if let Some(err) = abort {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(w) = writer {
                let _ = w.join();
            }
            let _ = (out_reader.join(), err_reader.join());
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    Ok(ProcessOutput {
        status,
        stdout: out_reader.join().unwrap_or_default(),
        stderr: err_reader.join().unwrap_or_default(),
    })
}

const GRIM_TIMEOUT: Duration = Duration::from_secs(15);

fn grim(extra_args: &[String], deadline: Option<Instant>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("grim");
    crate::session::current().apply_subprocess_env(&mut cmd);
    cmd.args(["-t", "png", "-l", "0"]).args(extra_args).arg("-");
    let effective_deadline = Some(deadline.unwrap_or_else(|| Instant::now() + GRIM_TIMEOUT));
    let out = run_process_cancellable(cmd, "grim", None, effective_deadline, &|| false)?;
    if !out.status.success() {
        return Err(anyhow!(
            "grim failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if out.stdout.is_empty() {
        return Err(anyhow!("grim produced no image data"));
    }
    Ok(out.stdout)
}

fn output_area(output_name: &str, deadline: Option<Instant>) -> Option<crate::placement::Rect> {
    crate::placement::output_rect(&crate::ipc::listed_until("outputs", deadline), output_name)
}

pub fn grim_supports_toplevel_capture() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let mut cmd = Command::new("grim");
        cmd.arg("-h");
        run_process_cancellable(
            cmd,
            "grim -h",
            None,
            Some(Instant::now() + Duration::from_secs(5)),
            &|| false,
        )
        .map(|out| {
            String::from_utf8_lossy(&out.stdout).contains("-T <")
                || String::from_utf8_lossy(&out.stderr).contains("-T <")
        })
        .unwrap_or(false)
    })
}

fn visibility_note(window_id: &str, on_screen: OnScreen) -> Option<String> {
    match on_screen {
        OnScreen::FullyInView => None,
        OnScreen::Hidden => Some(
            "The window is not currently shown (its workspace is hidden or it is minimized), so \
             these screen coordinates only apply after switching to its workspace."
                .to_owned(),
        ),
        OnScreen::PartlyInView | OnScreen::ScrolledOutOfView => Some(format!(
            "The window is partly or entirely scrolled out of view, so some of these screen \
             coordinates are off screen; call focus_window with {window_id} to bring it into \
             view before clicking."
        )),
    }
}

const OLDER_GRIM: &str = "capturing a window by itself needs grim 1.5 or newer (`grim -T`); \
                          this grim can only capture what is displayed";

fn capture_from_screen(
    window_id: &str,
    placement: &crate::ipc::WindowPlacement,
    deadline: Option<Instant>,
) -> Result<(Vec<u8>, Vec<String>)> {
    match placement.on_screen {
        OnScreen::Hidden => {
            return Err(anyhow!(
                "window {window_id} is not currently shown, and {OLDER_GRIM}. Switch to its \
                 workspace first, or upgrade grim."
            ));
        }
        OnScreen::PartlyInView | OnScreen::ScrolledOutOfView => {
            return Err(anyhow!(
                "window {window_id} is partly or entirely scrolled out of view, and \
                 {OLDER_GRIM}. Call focus_window to bring it into view first, or upgrade grim."
            ));
        }
        OnScreen::FullyInView => {}
    }
    if let Some(cover) = placement
        .drawn_over
        .iter()
        .find(|cover| cover.hides_most_of_it)
    {
        return Err(anyhow!(
            "window {window_id} is covered by {}, and {OLDER_GRIM}, so the picture would show \
             that instead of the window. Close it first, or upgrade grim.",
            cover.description
        ));
    }
    let mut notes = vec![
        "This grim (older than 1.5) cannot capture a window by itself, so this is the screen \
         area the window occupies: anything drawn on top of it is included."
            .to_owned(),
    ];
    if !placement.drawn_over.is_empty() {
        let overlapping: Vec<&str> = placement
            .drawn_over
            .iter()
            .map(|cover| cover.description.as_str())
            .collect();
        notes.push(format!("Partly covered by {}.", overlapping.join(", ")));
    }
    Ok((
        grim(&["-g".into(), placement.geometry.clone()], deadline)?,
        notes,
    ))
}

struct WindowPicture {
    png: Vec<u8>,
    placement: crate::ipc::WindowPlacement,
    notes: Vec<String>,
    captured_by: &'static str,
}

fn capture_window_with_placement(
    window_id: &str,
    placement: crate::ipc::WindowPlacement,
    deadline: Option<Instant>,
) -> Result<WindowPicture> {
    let visibility = || {
        visibility_note(window_id, placement.on_screen)
            .into_iter()
            .collect()
    };
    match crate::window_capture::capture_until(window_id, deadline) {
        NativeCapture::Captured(png) => {
            let notes = visibility();
            return Ok(WindowPicture {
                png,
                placement,
                notes,
                captured_by: "umbriel",
            });
        }
        NativeCapture::NoSuchWindow => {
            return Err(anyhow!("no window with id {window_id} can be captured"));
        }
        NativeCapture::Unavailable(reason) => {
            if !grim_supports_toplevel_capture() {
                let (png, notes) =
                    capture_from_screen(window_id, &placement, deadline).map_err(|error| {
                        anyhow!(
                            "{error:#} (umbriel-mcp could not capture the window itself either: \
                             {reason})"
                        )
                    })?;
                return Ok(WindowPicture {
                    png,
                    placement,
                    notes,
                    captured_by: "screen area (grim)",
                });
            }
        }
    }
    let png = grim(&["-T".into(), window_id.to_owned()], deadline).map_err(|error| {
        if error.to_string().contains("cannot find toplevel") {
            anyhow!("no window with id {window_id} can be captured")
        } else {
            error
        }
    })?;
    let notes = visibility();
    Ok(WindowPicture {
        png,
        placement,
        notes,
        captured_by: "grim -T",
    })
}

fn capture_window(window_id: &str, deadline: Option<Instant>) -> Result<WindowPicture> {
    let placement = crate::ipc::window_placement_until(window_id, deadline)?;
    capture_window_with_placement(window_id, placement, deadline)
}

fn capture_window_image(picture: WindowPicture, max_width: u32) -> Result<Capture> {
    let (width, height) = picture.placement.size;
    let mut capture = Capture::from_png(&picture.png, picture.placement.origin, max_width)?
        .covering_screen_area(width, height);
    capture.shown_on_screen = picture.placement.shown_on_screen;
    capture.window_title = picture.placement.title;
    capture.notes = picture.notes;
    capture.captured_by = picture.captured_by;
    Ok(capture)
}

fn capture_whole_screen(
    png: &[u8],
    outputs: &[serde_json::Value],
    max_width: u32,
) -> Result<Capture> {
    match crate::placement::desktop_bounds(outputs) {
        Some(bounds) => Ok(Capture::from_png(png, (bounds.x, bounds.y), max_width)?
            .covering_screen_area(bounds.width, bounds.height)),
        None => Capture::from_png(png, (0, 0), max_width),
    }
}

pub fn capture_until(area: &Area, max_width: u32, deadline: Option<Instant>) -> Result<Capture> {
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        return Err(anyhow!("operation timed out"));
    }
    match area {
        Area::Window(id) => {
            let picture = capture_window(id, deadline)?;
            capture_window_image(picture, max_width)
        }
        Area::Output(name) => {
            let png = grim(&["-o".into(), name.to_string()], deadline)?;
            match output_area(name, deadline) {
                Some(area) => Ok(Capture::from_png(&png, (area.x, area.y), max_width)?
                    .covering_screen_area(area.width, area.height)),
                None => Capture::from_png(&png, (0, 0), max_width),
            }
        }
        Area::Region(region) => {
            let png = grim(&["-g".into(), region.geometry()], deadline)?;
            Ok(Capture::from_png(&png, (region.x, region.y), max_width)?
                .covering_screen_area(i64::from(region.width), i64::from(region.height)))
        }
        Area::WholeScreen => {
            let png = grim(&[], deadline)?;
            let outputs = crate::ipc::listed_until("outputs", deadline);
            capture_whole_screen(&png, &outputs, max_width)
        }
    }
}

pub struct PixelRead {
    pub sample: PixelSample,
    pub screen_x: i64,
    pub screen_y: i64,
    pub capture_x: u32,
    pub capture_y: u32,
    pub monitor_native_x: Option<u32>,
    pub monitor_native_y: Option<u32>,
    pub output: Option<String>,
    pub captured_by: &'static str,
    pub shown_on_screen: bool,
    pub notes: Vec<String>,
}

fn compute_monitor_native(
    outputs: &[serde_json::Value],
    screen_x: i64,
    screen_y: i64,
) -> (Option<String>, Option<u32>, Option<u32>) {
    let Some((name, rect, scale)) =
        crate::placement::output_info_containing_point(outputs, screen_x, screen_y)
    else {
        return (None, None, None);
    };
    let nx = (((screen_x - rect.x) as f64 + 0.5) * scale)
        .floor()
        .max(0.0) as u32;
    let ny = (((screen_y - rect.y) as f64 + 0.5) * scale)
        .floor()
        .max(0.0) as u32;
    (name, Some(nx), Some(ny))
}

pub fn sample_pixel_at(
    window_id: Option<&str>,
    x: i32,
    y: i32,
    sample_size: u32,
    deadline: Option<Instant>,
) -> Result<PixelRead> {
    let sample_size = validate_sample_size(sample_size)?;
    let (shot, screen_x, screen_y, outputs, fallback_output) = match window_id {
        Some(id) => {
            let id = id.trim();
            if id.is_empty() {
                return Err(anyhow!("window_id must not be empty"));
            }
            let placement = crate::ipc::window_placement_until(id, deadline)?;
            let (width, height) = placement.size;
            if x < 0 || y < 0 || i64::from(x) >= width || i64::from(y) >= height {
                return Err(anyhow!(
                    "({x}, {y}) is outside window {id}, which is {width}x{height}; x and y \
                     count from its top-left corner"
                ));
            }
            let (sx, sy) = (
                placement.origin.0 + i64::from(x),
                placement.origin.1 + i64::from(y),
            );
            let shot =
                capture_window_image(capture_window_with_placement(id, placement, deadline)?, 0)?;
            let outputs = crate::ipc::listed_until("outputs", deadline);
            (shot, sx, sy, outputs, None)
        }
        None => {
            let (sx, sy) = (i64::from(x), i64::from(y));
            let outputs = crate::ipc::listed_until("outputs", deadline);
            let (out_name, rect, _) = crate::placement::output_info_containing_point(
                &outputs, sx, sy,
            )
            .ok_or_else(|| anyhow!("screen point ({sx}, {sy}) is outside all enabled outputs"))?;
            let region = minimal_pixel_region(rect, sx, sy, sample_size)?;
            let shot = capture_until(&Area::Region(region), 0, deadline)?;
            (shot, sx, sy, outputs, out_name)
        }
    };
    let sample = shot.sample_pixel(screen_x, screen_y, sample_size)?;
    let (resolved_name, monitor_native_x, monitor_native_y) =
        compute_monitor_native(&outputs, screen_x, screen_y);
    let (capture_x, capture_y) = (sample.native_x, sample.native_y);
    Ok(PixelRead {
        sample,
        screen_x,
        screen_y,
        capture_x,
        capture_y,
        monitor_native_x,
        monitor_native_y,
        output: resolved_name.or(fallback_output),
        captured_by: shot.captured_by,
        shown_on_screen: shot.shown_on_screen,
        notes: shot.notes,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum LayerVisibilityCheck {
    VisuallyHidden,
    VisiblyOccluding { changed_ratio: f64 },
    Unverifiable(String),
}

pub fn compare_patch_images(desktop: &DynamicImage, window: &DynamicImage) -> f64 {
    let win_rgb = window.to_rgb8();
    let (ww, wh) = win_rgb.dimensions();
    if ww == 0 || wh == 0 {
        return 0.0;
    }
    let desk_rgb = if desktop.width() == ww && desktop.height() == wh {
        desktop.to_rgb8()
    } else {
        desktop.resize_exact(ww, wh, FilterType::Triangle).to_rgb8()
    };
    let mut differed = 0usize;
    let total = (ww as usize) * (wh as usize);
    for (dp, wp) in desk_rgb.pixels().zip(win_rgb.pixels()) {
        let dr = dp[0].abs_diff(wp[0]);
        let dg = dp[1].abs_diff(wp[1]);
        let db = dp[2].abs_diff(wp[2]);
        if dr.max(dg).max(db) > 18 {
            differed += 1;
        }
    }
    differed as f64 / total.max(1) as f64
}

pub fn verify_layer_occlusion_in_rect(
    window_id: &str,
    placement: &crate::ipc::WindowPlacement,
    probe: crate::placement::Rect,
    deadline: Option<Instant>,
) -> LayerVisibilityCheck {
    let diff = (|| -> Result<f64, String> {
        if probe.width <= 0 || probe.height <= 0 {
            return Err("probe region has non-positive dimensions".into());
        }
        let region = Region {
            x: probe.x,
            y: probe.y,
            width: probe.width as u32,
            height: probe.height as u32,
        };
        let desk = capture_until(&Area::Region(region), 0, deadline)
            .map_err(|e| format!("desktop region capture failed: {e}"))?;
        let native_png = match crate::window_capture::capture_until(window_id, deadline) {
            NativeCapture::Captured(png) => png,
            NativeCapture::NoSuchWindow => {
                return Err("window disappeared before native capture".into());
            }
            NativeCapture::Unavailable(reason) => {
                return Err(format!("native window capture unavailable: {reason}"));
            }
        };
        let win_img = image::load_from_memory(&native_png)
            .map_err(|e| format!("could not decode native window capture: {e}"))?;
        let sx = f64::from(win_img.width()) / placement.size.0.max(1) as f64;
        let sy = f64::from(win_img.height()) / placement.size.1.max(1) as f64;
        let cx = ((probe.x - placement.origin.0).max(0) as f64 * sx)
            .floor()
            .clamp(0.0, win_img.width().saturating_sub(1) as f64) as u32;
        let cy = ((probe.y - placement.origin.1).max(0) as f64 * sy)
            .floor()
            .clamp(0.0, win_img.height().saturating_sub(1) as f64) as u32;
        let cw = ((probe.width as f64 * sx).round() as u32)
            .clamp(1, win_img.width().saturating_sub(cx).max(1));
        let ch = ((probe.height as f64 * sy).round() as u32)
            .clamp(1, win_img.height().saturating_sub(cy).max(1));
        Ok(compare_patch_images(
            &desk.decoded,
            &win_img.crop_imm(cx, cy, cw, ch),
        ))
    })();
    match diff {
        Err(reason) => LayerVisibilityCheck::Unverifiable(reason),
        Ok(changed_ratio) if changed_ratio >= 0.05 => {
            LayerVisibilityCheck::VisiblyOccluding { changed_ratio }
        }
        Ok(_) => LayerVisibilityCheck::VisuallyHidden,
    }
}

const TESSERACT_INSTALL_ADVICE: &str = "run `umbriel-mcp doctor` to see what to install";
const MAX_CONCURRENT_OCR: usize = 4;
const OCR_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_UPSCALE_PIXELS: u64 = 2_200_000;

struct OcrLimiter {
    active: Mutex<usize>,
    available: Condvar,
}

impl OcrLimiter {
    const fn new() -> Self {
        Self {
            active: Mutex::new(0),
            available: Condvar::new(),
        }
    }

    fn acquire(&self, is_cancelled: &dyn Fn() -> bool) -> Result<OcrPermit<'_>> {
        let mut active = self.active.lock().unwrap_or_else(|p| p.into_inner());
        while *active >= MAX_CONCURRENT_OCR {
            if is_cancelled() {
                return Err(anyhow!("OCR was cancelled while waiting for a worker slot"));
            }
            let (guard, _) = self
                .available
                .wait_timeout(active, Duration::from_millis(25))
                .unwrap_or_else(|p| p.into_inner());
            active = guard;
        }
        if is_cancelled() {
            return Err(anyhow!("OCR was cancelled"));
        }
        *active += 1;
        Ok(OcrPermit { limiter: self })
    }
}

struct OcrPermit<'a> {
    limiter: &'a OcrLimiter,
}

impl Drop for OcrPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .limiter
            .active
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *active = active.saturating_sub(1);
        self.limiter.available.notify_one();
    }
}

static OCR_LIMITER: OcrLimiter = OcrLimiter::new();

const LOCAL_BLOCK_SIZE: usize = 16;
const TILE_MAX_W: u32 = 1280;
const TILE_MAX_H: u32 = 1080;
const TILE_OVERLAP: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImagePolarity {
    Light,
    Dark,
    Mixed,
}

fn block_medians(gray: &image::GrayImage) -> (usize, usize, Vec<u8>) {
    let w = gray.width() as usize;
    let h = gray.height() as usize;
    if w == 0 || h == 0 {
        return (0, 0, Vec::new());
    }
    let px = gray.as_raw();
    let bw = w.div_ceil(LOCAL_BLOCK_SIZE);
    let bh = h.div_ceil(LOCAL_BLOCK_SIZE);
    let mut medians = Vec::with_capacity(bw * bh);
    let mut scratch = Vec::with_capacity(64);
    for by in 0..bh {
        let y0 = by * LOCAL_BLOCK_SIZE;
        let y1 = h.min(y0 + LOCAL_BLOCK_SIZE);
        for bx in 0..bw {
            let x0 = bx * LOCAL_BLOCK_SIZE;
            let x1 = w.min(x0 + LOCAL_BLOCK_SIZE);
            let step = if (x1 - x0) * (y1 - y0) <= 64 { 1 } else { 2 };
            scratch.clear();
            for y in (y0..y1).step_by(step) {
                let row = y * w;
                for x in (x0..x1).step_by(step) {
                    scratch.push(px[row + x]);
                }
            }
            scratch.sort_unstable();
            medians.push(scratch[scratch.len() / 2]);
        }
    }
    (bw, bh, medians)
}

fn analyze_polarity(gray: &image::GrayImage) -> ImagePolarity {
    let (_, _, mut medians) = block_medians(gray);
    if medians.is_empty() {
        return ImagePolarity::Light;
    }
    let dark_blocks = medians.iter().filter(|&&m| m < 128).count();
    let light_blocks = medians.len() - dark_blocks;
    medians.sort_unstable();
    let total = medians.len();
    let p10 = medians[total / 10];
    let p90 = medians[(9 * total) / 10];
    let spread = p90.saturating_sub(p10);
    let dark_ratio = dark_blocks as f64 / total as f64;
    let light_ratio = light_blocks as f64 / total as f64;
    if dark_ratio < 0.04 && spread < 60 {
        ImagePolarity::Light
    } else if light_ratio < 0.04 && spread < 60 {
        ImagePolarity::Dark
    } else {
        ImagePolarity::Mixed
    }
}

fn local_bg_normalize(gray: &image::GrayImage) -> image::GrayImage {
    let w = gray.width() as usize;
    let h = gray.height() as usize;
    let (bw, bh, raw_bg) = block_medians(gray);
    if raw_bg.is_empty() {
        return gray.clone();
    }
    let px = gray.as_raw();

    // Despeckle isolated glyph-interior blocks (e.g. large bold strokes on white) while
    // preserving >=1-block-tall toolbars and menus.
    let mut bg_grid = raw_bg.clone();
    let mut nbrs = [0u8; 8];
    for by in 0..bh {
        for bx in 0..bw {
            let m = raw_bg[by * bw + bx];
            let mut nlen = 0usize;
            for ny in by.saturating_sub(1)..=(by + 1).min(bh - 1) {
                for nx in bx.saturating_sub(1)..=(bx + 1).min(bw - 1) {
                    if (nx, ny) != (bx, by) {
                        nbrs[nlen] = raw_bg[ny * bw + nx];
                        nlen += 1;
                    }
                }
            }
            if nlen >= 4
                && nbrs[..nlen]
                    .iter()
                    .filter(|&&n| n.abs_diff(m) <= 45)
                    .count()
                    < 3
            {
                nbrs[..nlen].sort_unstable();
                bg_grid[by * bw + bx] = nbrs[nlen / 2];
            }
        }
    }

    let mut out = vec![255u8; w * h];
    let mut svals = Vec::with_capacity(LOCAL_BLOCK_SIZE);
    for y in 0..h {
        let row = y * w;
        let by = (y / LOCAL_BLOCK_SIZE).min(bh - 1);
        let bg_row = by * bw;
        for bx in 0..bw {
            let x0 = bx * LOCAL_BLOCK_SIZE;
            let x1 = w.min(x0 + LOCAL_BLOCK_SIZE);
            let bg2d = bg_grid[bg_row + bx];
            svals.clear();
            svals.extend_from_slice(&px[row + x0..row + x1]);
            svals.sort_unstable();
            let n = svals.len();
            let smed = svals[n / 2];
            let slo = svals[0];
            let shi = svals[n - 1];
            let q25 = svals[n / 4];
            let q75 = svals[(3 * n) / 4];
            let bg = if smed.abs_diff(bg2d) > 25
                && q75.saturating_sub(q25) <= 16
                && !(bg2d > 200 && smed < 60)
                && !(bg2d < 60 && smed > 200)
            {
                smed
            } else {
                bg2d
            };
            let is_dark = if bg < 100 {
                true
            } else if bg > 170 {
                false
            } else {
                shi.saturating_sub(bg) >= bg.saturating_sub(slo)
            };
            for x in x0..x1 {
                let v = px[row + x];
                let diff = if is_dark {
                    v.saturating_sub(bg)
                } else {
                    bg.saturating_sub(v)
                };
                out[row + x] = if diff <= 12 {
                    255
                } else {
                    let scaled = (f32::from(diff) * 1.6).round() as i32;
                    (255 - scaled).clamp(0, 255) as u8
                };
            }
        }
    }
    image::GrayImage::from_raw(w as u32, h as u32, out)
        .expect("output buffer matches gray dimensions")
}

fn preprocess_for_ocr(gray: &image::GrayImage) -> image::GrayImage {
    match analyze_polarity(gray) {
        ImagePolarity::Light => gray.clone(),
        ImagePolarity::Dark => {
            let mut hist = [0u32; 256];
            for &v in gray.as_raw() {
                hist[usize::from(v)] += 1;
            }
            let mid = gray.as_raw().len() as u32 / 2;
            let (mut acc, mut bg) = (0u32, 0u8);
            for (v, &c) in hist.iter().enumerate() {
                acc += c;
                if acc > mid {
                    bg = v as u8;
                    break;
                }
            }
            let bg_inv = 255u8.saturating_sub(bg);
            let span = bg_inv.max(32) as f32;
            let out: Vec<u8> = gray
                .as_raw()
                .iter()
                .map(|&v| {
                    let inv = 255u8.saturating_sub(v);
                    if inv >= bg_inv {
                        255
                    } else {
                        ((f32::from(inv) / span) * 255.0).round().clamp(0.0, 255.0) as u8
                    }
                })
                .collect();
            image::GrayImage::from_raw(gray.width(), gray.height(), out)
                .expect("output buffer matches gray dimensions")
        }
        ImagePolarity::Mixed => local_bg_normalize(gray),
    }
}

fn encode_gray_png(gray: &image::GrayImage) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    DynamicImage::ImageLuma8(gray.clone())
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    Ok(png)
}

#[derive(Clone, Copy, Debug)]
struct OcrTile {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

fn compute_ocr_tiles(width: u32, height: u32) -> Vec<OcrTile> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let mut tiles = Vec::new();
    let mut y = 0u32;
    loop {
        let y_end = (y + TILE_MAX_H).min(height);
        let th = y_end - y;
        let mut x = 0u32;
        loop {
            let x_end = (x + TILE_MAX_W).min(width);
            let tw = x_end - x;
            tiles.push(OcrTile {
                x,
                y,
                width: tw,
                height: th,
            });
            if x_end >= width {
                break;
            }
            x = x_end.saturating_sub(TILE_OVERLAP);
        }
        if y_end >= height {
            break;
        }
        y = y_end.saturating_sub(TILE_OVERLAP);
    }
    tiles
}

fn tile_has_contrast(gray: &image::GrayImage) -> bool {
    let raw = gray.as_raw();
    if raw.is_empty() {
        return false;
    }
    let mut lo = 255u8;
    let mut hi = 0u8;
    for &v in raw.iter().step_by(4) {
        lo = lo.min(v);
        hi = hi.max(v);
        if hi.saturating_sub(lo) >= 20 {
            return true;
        }
    }
    false
}

fn explain_tesseract_failure(stderr: &str) -> anyhow::Error {
    let detail = stderr.trim();
    if detail.contains("traineddata") || detail.contains("tessdata") {
        anyhow!(
            "tesseract has no English language data ({detail}); install tesseract-data-eng (Arch), tesseract-ocr-eng (Debian/Ubuntu) or tesseract-langpack-eng (Fedora)"
        )
    } else {
        anyhow!("tesseract failed: {detail}")
    }
}

fn tesseract_png_cancellable(
    png: &[u8],
    extra: &[&str],
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<String> {
    let _permit = OCR_LIMITER.acquire(is_cancelled)?;
    let mut cmd = Command::new("tesseract");
    cmd.args(["stdin", "stdout"]).args(extra);
    let out = run_process_cancellable(
        cmd,
        "tesseract OCR",
        Some(png),
        Some(Instant::now() + OCR_TIMEOUT),
        is_cancelled,
    )
    .map_err(|err| {
        let msg = err.to_string();
        if msg.starts_with("cannot run ") {
            anyhow!("{msg}; {TESSERACT_INSTALL_ADVICE}")
        } else {
            err
        }
    })?;
    if !out.status.success() {
        return Err(explain_tesseract_failure(&String::from_utf8_lossy(
            &out.stderr,
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn ocr_single_region_cancellable(
    gray: &image::GrayImage,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<RecognisedWord>> {
    let normalized = preprocess_for_ocr(gray);
    let upscaled = image::imageops::resize(
        &normalized,
        normalized.width().saturating_mul(2).max(1),
        normalized.height().saturating_mul(2).max(1),
        FilterType::CatmullRom,
    );
    let png = encode_gray_png(&upscaled)?;
    let tsv = tesseract_png_cancellable(&png, &["--psm", "11", "tsv"], is_cancelled)?;
    Ok(recognised_words_scaled(&tsv, 2.0))
}

#[derive(Clone)]
struct TileWord {
    word: RecognisedWord,
    seam_margin: f32,
}

fn seam_margin_for_word(word: &RecognisedWord, tile: OcrTile, full_w: u32, full_h: u32) -> f32 {
    let cx = word.left + word.width / 2.0;
    let cy = word.top + word.height / 2.0;
    let mut margin = f32::MAX;
    if tile.x > 0 {
        margin = margin.min(cx - tile.x as f32);
    }
    if tile.x + tile.width < full_w {
        margin = margin.min((tile.x + tile.width) as f32 - cx);
    }
    if tile.y > 0 {
        margin = margin.min(cy - tile.y as f32);
    }
    if tile.y + tile.height < full_h {
        margin = margin.min((tile.y + tile.height) as f32 - cy);
    }
    margin
}

fn norm_word_key(s: &str) -> String {
    s.trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase()
}

fn overlap_ratios(a: &RecognisedWord, b: &RecognisedWord) -> (f32, f32) {
    let iw = (a.right().min(b.right()) - a.left.max(b.left)).max(0.0);
    let ih = (a.bottom().min(b.bottom()) - a.top.max(b.top)).max(0.0);
    let inter = iw * ih;
    if inter <= 0.0 {
        return (0.0, 0.0);
    }
    let area_a = (a.width * a.height).max(1.0);
    let area_b = (b.width * b.height).max(1.0);
    (
        inter / (area_a + area_b - inter).max(1.0),
        inter / area_a.min(area_b),
    )
}

fn deduplicate_tile_words(tile_words: Vec<TileWord>) -> Vec<RecognisedWord> {
    let mut kept: Vec<TileWord> = Vec::new();
    for cand in tile_words {
        if let Some(existing) = kept.iter_mut().find(|e| {
            let (iou, cover) = overlap_ratios(&e.word, &cand.word);
            (iou >= 0.35 || cover >= 0.55)
                && (cover >= 0.70 || norm_word_key(&e.word.text) == norm_word_key(&cand.word.text))
        }) {
            let diff = cand.seam_margin - existing.seam_margin;
            if diff > 4.0 || (diff.abs() <= 4.0 && cand.word.confidence > existing.word.confidence)
            {
                *existing = cand;
            }
        } else {
            kept.push(cand);
        }
    }
    kept.into_iter().map(|tw| tw.word).collect()
}

fn run_ocr_words_from_image(
    decoded: &DynamicImage,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<RecognisedWord>> {
    let gray = decoded.to_luma8();
    let pixels = u64::from(gray.width()) * u64::from(gray.height());
    if pixels <= MAX_UPSCALE_PIXELS {
        return ocr_single_region_cancellable(&gray, is_cancelled);
    }

    let (full_w, full_h) = gray.dimensions();
    let tiles = compute_ocr_tiles(full_w, full_h);
    let mut all_tile_words: Vec<TileWord> = Vec::new();
    std::thread::scope(|scope| -> Result<()> {
        let mut handles = Vec::new();
        for tile in tiles {
            let sub = image::imageops::crop_imm(&gray, tile.x, tile.y, tile.width, tile.height)
                .to_image();
            if !tile_has_contrast(&sub) {
                continue;
            }
            handles.push(scope.spawn(move || -> Result<Vec<TileWord>> {
                let words = ocr_single_region_cancellable(&sub, is_cancelled)?;
                Ok(words
                    .into_iter()
                    .map(|mut w| {
                        w.left += tile.x as f32;
                        w.top += tile.y as f32;
                        let seam_margin = seam_margin_for_word(&w, tile, full_w, full_h);
                        TileWord {
                            word: w,
                            seam_margin,
                        }
                    })
                    .collect())
            }));
        }
        for handle in handles {
            let chunk = handle
                .join()
                .map_err(|_| anyhow!("tiled OCR worker panicked"))??;
            all_tile_words.extend(chunk);
        }
        Ok(())
    })?;
    Ok(deduplicate_tile_words(all_tile_words))
}

fn read_text_from_image(
    decoded: &DynamicImage,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<String> {
    let words = run_ocr_words_from_image(decoded, is_cancelled)?;
    let lines: Vec<String> = rows_top_to_bottom(words)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|w| w.text)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|line| !line.is_empty())
        .collect();
    Ok(lines.join("\n"))
}

#[cfg(test)]
pub fn read_text(image_bytes: &[u8]) -> Result<String> {
    let decoded = image::load_from_memory(image_bytes)
        .context("could not decode the image for text recognition")?;
    read_text_from_image(&decoded, &|| false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchKind {
    ExactLabel,
    WholeWord,
    Substring,
}

impl MatchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MatchKind::ExactLabel => "exact_label",
            MatchKind::WholeWord => "whole_word",
            MatchKind::Substring => "substring",
        }
    }
}

pub struct TextMatch {
    pub text: String,
    pub phrase: String,
    pub confidence: f32,
    pub center_x: u32,
    pub center_y: u32,
    pub match_kind: MatchKind,
    pub standalone: bool,
    pub exact_case: bool,
}

#[derive(Clone)]
struct RecognisedWord {
    text: String,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    confidence: f32,
}

impl RecognisedWord {
    fn right(&self) -> f32 {
        self.left + self.width
    }

    fn bottom(&self) -> f32 {
        self.top + self.height
    }

    fn continues_phrase_of(&self, previous: &RecognisedWord) -> bool {
        let line_height = self.height.max(previous.height);
        let self_cy = self.top + self.height / 2.0;
        let prev_cy = previous.top + previous.height / 2.0;
        let on_same_baseline = (self_cy - prev_cy).abs() <= line_height * 0.55;
        let gap = self.left - previous.right();
        on_same_baseline
            && gap >= -line_height * 0.25
            && gap <= line_height * WORD_GAP_LIMIT_IN_LINE_HEIGHTS
    }
}

fn recognised_words_scaled(tsv: &str, scale: f32) -> Vec<RecognisedWord> {
    let inv_scale = if scale > 0.0 { 1.0 / scale } else { 1.0 };
    tsv.lines()
        .skip(1)
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            if columns.len() < MINIMUM_WORD_COLUMNS {
                return None;
            }
            let text = columns[11].trim();
            let number = |index: usize| columns[index].parse::<f32>().ok();
            let confidence = number(10)?;
            if text.is_empty() || confidence < 0.0 {
                return None;
            }
            Some(RecognisedWord {
                text: text.to_owned(),
                left: number(6)? * inv_scale,
                top: number(7)? * inv_scale,
                width: number(8)? * inv_scale,
                height: number(9)? * inv_scale,
                confidence,
            })
        })
        .collect()
}

#[cfg(test)]
fn recognised_words(tsv: &str) -> Vec<RecognisedWord> {
    recognised_words_scaled(tsv, 1.0)
}

fn rows_top_to_bottom(mut words: Vec<RecognisedWord>) -> Vec<Vec<RecognisedWord>> {
    words.sort_by(|a, b| a.top.total_cmp(&b.top));
    let mut rows: Vec<Vec<RecognisedWord>> = Vec::new();
    for word in words {
        let word_cy = word.top + word.height / 2.0;
        let joins_current_row = rows
            .last()
            .and_then(|row| row.first())
            .is_some_and(|first| {
                let first_cy = first.top + first.height / 2.0;
                (word_cy - first_cy).abs() <= word.height.max(first.height) * 0.55
            });
        match rows.last_mut() {
            Some(row) if joins_current_row => row.push(word),
            _ => rows.push(vec![word]),
        }
    }
    for row in &mut rows {
        row.sort_by(|a, b| a.left.total_cmp(&b.left));
    }
    rows
}

fn phrases_in_reading_order(words: Vec<RecognisedWord>) -> Vec<Vec<RecognisedWord>> {
    let mut phrases: Vec<Vec<RecognisedWord>> = Vec::new();
    for word in rows_top_to_bottom(words).into_iter().flatten() {
        match phrases.last_mut() {
            Some(phrase)
                if phrase
                    .last()
                    .is_some_and(|last| word.continues_phrase_of(last)) =>
            {
                phrase.push(word)
            }
            _ => phrases.push(vec![word]),
        }
    }
    phrases
}

fn is_word_boundary(text: &str, byte_idx: usize, before: bool) -> bool {
    if before {
        byte_idx == 0
            || !text[..byte_idx]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
    } else {
        byte_idx == text.len()
            || !text[byte_idx..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
    }
}

fn matches_in_phrase(
    phrase: &[RecognisedWord],
    wanted_lower: &str,
    wanted_raw: &str,
) -> Vec<TextMatch> {
    let mut joined_lower = String::new();
    let mut phrase_raw = String::new();
    let mut spans = Vec::new();
    for word in phrase {
        if !joined_lower.is_empty() {
            joined_lower.push(' ');
            phrase_raw.push(' ');
        }
        let start = joined_lower.len();
        joined_lower.push_str(&word.text.to_lowercase());
        phrase_raw.push_str(&word.text);
        spans.push(start..joined_lower.len());
    }
    joined_lower
        .match_indices(wanted_lower)
        .map(|(start, found)| {
            let end = start + found.len();
            let covered: Vec<&RecognisedWord> = phrase
                .iter()
                .zip(&spans)
                .filter(|(_, span)| span.start < end && span.end > start)
                .map(|(word, _)| word)
                .collect();
            let left = covered.iter().map(|w| w.left).fold(f32::MAX, f32::min);
            let top = covered.iter().map(|w| w.top).fold(f32::MAX, f32::min);
            let right = covered.iter().map(|w| w.right()).fold(f32::MIN, f32::max);
            let bottom = covered.iter().map(|w| w.bottom()).fold(f32::MIN, f32::max);
            let confidence =
                covered.iter().map(|w| w.confidence).sum::<f32>() / covered.len() as f32;
            let text = covered
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let match_kind = if start == 0 && end == joined_lower.len() {
                MatchKind::ExactLabel
            } else if is_word_boundary(&joined_lower, start, true)
                && is_word_boundary(&joined_lower, end, false)
            {
                MatchKind::WholeWord
            } else {
                MatchKind::Substring
            };
            let exact_case = text == wanted_raw;
            TextMatch {
                text,
                phrase: phrase_raw.clone(),
                confidence,
                center_x: ((left + right) / 2.0).max(0.0) as u32,
                center_y: ((top + bottom) / 2.0).max(0.0) as u32,
                match_kind,
                standalone: match_kind == MatchKind::ExactLabel,
                exact_case,
            }
        })
        .collect()
}

fn matches_in_words(words: Vec<RecognisedWord>, needle: &str, exact: bool) -> Vec<TextMatch> {
    let wanted_raw = needle.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted_lower = wanted_raw.to_lowercase();
    if wanted_lower.is_empty() {
        return Vec::new();
    }
    let mut matches: Vec<TextMatch> = phrases_in_reading_order(words)
        .iter()
        .flat_map(|phrase| matches_in_phrase(phrase, &wanted_lower, &wanted_raw))
        .filter(|hit| !exact || hit.match_kind == MatchKind::ExactLabel)
        .collect();
    // Rank standalone labels ahead of whole-word prose matches and substring hits, keeping
    // reading order within each tier.
    matches.sort_by_key(|hit| (hit.match_kind, !hit.exact_case));
    matches
}

#[cfg(test)]
pub fn matches_in_tsv_with_options(tsv: &str, needle: &str, exact: bool) -> Vec<TextMatch> {
    matches_in_words(recognised_words(tsv), needle, exact)
}

#[cfg(test)]
pub fn matches_in_tsv(tsv: &str, needle: &str) -> Vec<TextMatch> {
    matches_in_tsv_with_options(tsv, needle, false)
}

pub fn top_tier_match_count(matches: &[TextMatch]) -> usize {
    let Some(first) = matches.first() else {
        return 0;
    };
    matches
        .iter()
        .take_while(|hit| hit.match_kind == first.match_kind)
        .count()
}

#[cfg(test)]
pub fn find_text(image_bytes: &[u8], needle: &str) -> Result<Vec<TextMatch>> {
    let decoded = image::load_from_memory(image_bytes)
        .context("could not decode the image for text recognition")?;
    let words = run_ocr_words_from_image(&decoded, &|| false)?;
    Ok(matches_in_words(words, needle, false))
}

#[cfg(test)]
mod tests {
    use super::{
        Area, Capture, Fingerprint, Region, clock_time, find_text, matches_in_tsv, read_text,
    };
    use image::{DynamicImage, ImageFormat};
    use std::io::Cursor;

    const WIDE_UI_FIXTURE: &[u8] = include_bytes!("../tests/fixtures/ocr-ui-wide.png");

    fn assert_near(actual: (u32, u32), expected: (u32, u32)) {
        let close = |a: u32, b: u32| a.abs_diff(b) <= 8;
        assert!(
            close(actual.0, expected.0) && close(actual.1, expected.1),
            "expected near {expected:?}, got {actual:?}"
        );
    }

    fn tsv_row(
        left: u32,
        top: u32,
        width: u32,
        height: u32,
        confidence: i32,
        word: &str,
    ) -> String {
        format!("5\t1\t1\t1\t1\t1\t{left}\t{top}\t{width}\t{height}\t{confidence}\t{word}")
    }

    fn tsv(rows: &[String]) -> String {
        let header = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext";
        std::iter::once(header.to_owned())
            .chain(rows.iter().cloned())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn reading_a_full_width_capture_finds_every_line_including_button_labels() {
        let text =
            read_text(WIDE_UI_FIXTURE).expect("tesseract with English data must be installed");

        for expected in [
            "Umbriel OCR Probe",
            "Settings",
            "Save",
            "Cancel",
            "quick brown fox 12345",
            "Open File",
        ] {
            assert!(
                text.contains(expected),
                "missing {expected:?} in OCR text:\n{text}"
            );
        }
    }

    #[test]
    fn a_button_label_is_found_at_its_native_pixel_position() {
        let found = find_text(WIDE_UI_FIXTURE, "cancel").expect("ocr");

        assert_eq!(
            found.len(),
            1,
            "{:?}",
            found.iter().map(|m| &m.text).collect::<Vec<_>>()
        );
        assert_near((found[0].center_x, found[0].center_y), (319, 174));
        assert!(found[0].confidence > 50.0);
    }

    #[test]
    fn a_multi_word_phrase_is_found_as_one_match_centered_on_the_phrase() {
        let found = find_text(WIDE_UI_FIXTURE, "Open File").expect("ocr");

        assert_eq!(found.len(), 1);
        assert_near((found[0].center_x, found[0].center_y), (96, 352));
        assert_eq!(found[0].text, "Open File");
    }

    #[test]
    fn neighbouring_buttons_are_not_glued_into_one_phrase() {
        assert!(
            find_text(WIDE_UI_FIXTURE, "Settings Save")
                .expect("ocr")
                .is_empty()
        );
        assert!(
            find_text(WIDE_UI_FIXTURE, "no such label")
                .expect("ocr")
                .is_empty()
        );
    }

    #[test]
    fn a_target_matches_inside_a_longer_word_and_ignores_case() {
        let found = find_text(WIDE_UI_FIXTURE, "SETTING").expect("ocr");

        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "Settings");
    }

    #[test]
    fn matches_come_from_each_occurrence_in_reading_order() {
        let rows = tsv(&[
            tsv_row(10, 10, 40, 12, 90, "Save"),
            tsv_row(10, 100, 40, 12, 90, "Save"),
        ]);

        let found = matches_in_tsv(&rows, "save");

        assert_eq!(found.len(), 2);
        assert_eq!((found[0].center_x, found[0].center_y), (30, 16));
        assert_eq!((found[1].center_x, found[1].center_y), (30, 106));
    }

    #[test]
    fn adjacent_words_on_one_baseline_form_a_phrase_but_distant_ones_do_not() {
        let rows = tsv(&[
            tsv_row(10, 50, 40, 12, 80, "Open"),
            tsv_row(54, 50, 30, 12, 90, "File"),
            tsv_row(400, 50, 40, 12, 90, "Close"),
        ]);

        assert_eq!(matches_in_tsv(&rows, "open file").len(), 1);
        assert!(matches_in_tsv(&rows, "file close").is_empty());
    }

    #[test]
    fn a_phrase_match_reports_the_average_confidence_of_its_words() {
        let rows = tsv(&[
            tsv_row(10, 50, 40, 12, 80, "Open"),
            tsv_row(54, 50, 30, 12, 90, "File"),
        ]);

        let found = matches_in_tsv(&rows, "Open File");

        assert!((found[0].confidence - 85.0).abs() < 0.01);
    }

    #[test]
    fn unrecognised_rows_and_negative_confidence_are_ignored() {
        let rows = tsv(&[
            "4\t1\t1\t1\t1\t0\t10\t10\t100\t12\t-1\t".to_owned(),
            tsv_row(10, 10, 40, 12, -1, "Save"),
            "short\trow".to_owned(),
            tsv_row(10, 40, 40, 12, 95, ""),
        ]);

        assert!(matches_in_tsv(&rows, "save").is_empty());
    }

    #[test]
    fn a_capture_keeps_the_native_image_for_text_recognition_and_downscales_only_the_preview() {
        let mut png = Vec::new();
        DynamicImage::new_rgb8(3840, 1080)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();

        let capture = Capture::from_png(&png, (1920, 0), 1024).unwrap();

        assert_eq!((capture.native_width, capture.native_height), (3840, 1080));
        assert_eq!((capture.encoded_width, capture.encoded_height), (1024, 288));
        assert_eq!((capture.origin_x, capture.origin_y), (1920, 0));
        let native = image::load_from_memory(&capture.native_png).unwrap();
        assert_eq!((native.width(), native.height()), (3840, 1080));
        let preview = image::load_from_memory(&capture.jpeg().unwrap()).unwrap();
        assert_eq!(preview.width(), 1024);
    }

    fn region(width: u32, height: u32) -> Region {
        Region {
            x: 10,
            y: 20,
            width,
            height,
        }
    }

    #[test]
    fn a_capture_area_is_chosen_by_at_most_one_target() {
        assert_eq!(
            Area::from_choice(None, None, None).unwrap(),
            Area::WholeScreen
        );
        assert_eq!(
            Area::from_choice(None, None, Some(region(5, 6))).unwrap(),
            Area::Region(region(5, 6))
        );
        let both = Area::from_choice(Some("DP-1".into()), Some("w".into()), None);
        assert!(both.unwrap_err().to_string().contains("only one"));
        assert!(Area::from_choice(None, None, Some(region(0, 6))).is_err());
    }

    fn fingerprint_of(image: image::GrayImage) -> Fingerprint {
        Fingerprint::of(&DynamicImage::ImageLuma8(image))
    }

    #[test]
    fn a_blinking_caret_is_not_a_change_but_a_new_panel_is() {
        let page = image::GrayImage::from_pixel(1920, 1080, image::Luma([240]));
        let mut with_caret = page.clone();
        for y in 500..518 {
            with_caret.put_pixel(900, y, image::Luma([0]));
        }
        let mut with_panel = page.clone();
        for x in 0..400 {
            for y in 0..300 {
                with_panel.put_pixel(x, y, image::Luma([40]));
            }
        }
        let page = fingerprint_of(page);
        assert!(!fingerprint_of(with_caret).differs_from(&page));
        assert!(fingerprint_of(with_panel).differs_from(&page));
    }

    #[test]
    fn capture_times_are_shown_to_the_millisecond() {
        let moment =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(86_400_000 + 3_723_045);
        assert_eq!(clock_time(moment), "01:02:03.045 UTC");
    }

    #[test]
    fn a_dense_page_with_slightly_uneven_baselines_is_read_without_panicking() {
        let mut tsv = String::from("header\n");
        for index in 0..400u32 {
            let top = index / 2 + (index % 7);
            let left = (index * 37) % 1800;
            tsv.push_str(&tsv_row(left, top, 30, 10, 90, &format!("w{index}")));
            tsv.push('\n');
        }
        tsv.push_str(&tsv_row(900, 600, 40, 10, 95, "History"));
        tsv.push('\n');

        let found = matches_in_tsv(&tsv, "history");

        assert_eq!(found.len(), 1);
        assert_near((found[0].center_x, found[0].center_y), (920, 605));
    }

    #[test]
    fn words_on_one_line_are_read_left_to_right_despite_uneven_baselines() {
        let tsv = [
            "header".to_owned(),
            tsv_row(200, 102, 40, 12, 90, "File"),
            tsv_row(100, 100, 40, 12, 90, "Open"),
            tsv_row(150, 104, 40, 12, 90, "the"),
        ]
        .join("\n");

        assert_eq!(matches_in_tsv(&tsv, "open the file").len(), 1);
    }

    fn blank_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        DynamicImage::new_rgb8(width, height)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        png
    }

    #[test]
    fn a_capture_from_a_scaled_monitor_maps_its_pixels_onto_the_logical_screen() {
        let capture = Capture::from_png(&blank_png(3840, 2160), (1920, 0), 1024)
            .unwrap()
            .covering_screen_area(1920, 1080);

        assert_eq!(capture.screen_point(200, 100), (2020, 50));
        let note = capture.coordinate_note();
        assert!(note.contains("covering a 1920x1080 screen area"), "{note}");
        assert!(note.contains("image_x * 1.8750 + 1920"), "{note}");
        assert!(note.contains("captured at 3840x2160 pixels"), "{note}");
    }

    #[test]
    fn an_unscaled_capture_maps_pixels_one_to_one() {
        let capture = Capture::from_png(&blank_png(900, 500), (12, 46), 1024)
            .unwrap()
            .covering_screen_area(900, 500);

        assert_eq!(capture.screen_point(10, 20), (22, 66));
        assert!(!capture.coordinate_note().contains("scaled"));
    }

    fn checkered_png(width: u32, height: u32, color_at: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut rgba = image::RgbaImage::new(width, height);
        for y in 0..height {
            for x in 0..width {
                rgba.put_pixel(x, y, image::Rgba(color_at(x, y)));
            }
        }
        let mut png = Vec::new();
        DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        png
    }

    #[test]
    fn pixel_sampling_handles_scaling_transforms_edges_and_validation() {
        // 1.5x fractional scaling with negative origin: 100x80 logical -> 150x120 native.
        let png = checkered_png(150, 120, |x, y| [(x % 256) as u8, (y % 256) as u8, 42, 255]);
        let cap = Capture::from_png(&png, (-500, -100), 0)
            .unwrap()
            .covering_screen_area(100, 80);
        let sample = cap.sample_pixel(-490, -90, 1).unwrap();
        assert_eq!((sample.native_x, sample.native_y), (15, 15));
        assert_eq!((sample.r, sample.g, sample.b, sample.a), (15, 15, 42, 255));
        assert_eq!((sample.hex.as_str(), sample.actual_samples), ("#0F0F2A", 1));
        for (x, y) in [(-501, -90), (-400, -90), (-490, -20)] {
            assert!(cap.sample_pixel(x, y, 1).is_err());
        }

        // Rotated 108x192 -> 135x240 at 1.25x with 3x3 corner & 5x5 interior averaging.
        let rot = checkered_png(135, 240, |x, y| {
            if (x, y) == (0, 0) {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        });
        let cap2 = Capture::from_png(&rot, (0, 0), 0)
            .unwrap()
            .covering_screen_area(108, 192);
        let corner = cap2.sample_pixel(0, 0, 3).unwrap();
        assert_eq!(
            (
                corner.native_x,
                corner.native_y,
                corner.actual_samples,
                corner.r,
                corner.g
            ),
            (0, 0, 4, 64, 191)
        );
        let interior = cap2.sample_pixel(50, 100, 5).unwrap();
        assert_eq!(
            (interior.actual_samples, interior.hex.as_str()),
            (25, "#00FF00")
        );
        assert!(cap2.sample_pixel(0, 0, 2).is_err());

        // Minimal pixel region clamping & empty window_id guard.
        let output = crate::placement::Rect {
            x: -1280,
            y: -200,
            width: 1280,
            height: 1024,
        };
        assert_eq!(
            super::minimal_pixel_region(output, -1280, -200, 1).unwrap(),
            Region {
                x: -1280,
                y: -200,
                width: 1,
                height: 1
            }
        );
        assert_eq!(
            super::minimal_pixel_region(output, -1280, -200, 5).unwrap(),
            Region {
                x: -1280,
                y: -200,
                width: 3,
                height: 3
            }
        );
        assert!(super::minimal_pixel_region(output, 0, 0, 1).is_err());
        assert!(
            super::sample_pixel_at(Some("   "), 10, 10, 1, None)
                .err()
                .unwrap()
                .to_string()
                .contains("window_id must not be empty")
        );
    }

    #[test]
    fn standalone_labels_rank_ahead_of_prose_and_exact_filters_prose() {
        let rows = tsv(&[
            tsv_row(10, 10, 40, 14, 95, "Click"),
            tsv_row(54, 10, 35, 14, 95, "Save"),
            tsv_row(93, 10, 20, 14, 95, "to"),
            tsv_row(117, 10, 35, 14, 95, "save"),
            tsv_row(156, 10, 55, 14, 95, "unsaved"),
            tsv_row(200, 120, 50, 20, 95, "Save"),
            tsv_row(300, 120, 50, 20, 95, "Save"),
        ]);
        let ranked = matches_in_tsv(&rows, "Save");
        assert_eq!(ranked.len(), 5);
        assert_eq!(
            (ranked[0].match_kind, ranked[0].center_x, ranked[0].center_y),
            (super::MatchKind::ExactLabel, 225, 130)
        );
        assert_eq!(
            (ranked[1].match_kind, ranked[1].center_x, ranked[1].center_y),
            (super::MatchKind::ExactLabel, 325, 130)
        );
        assert_eq!(super::top_tier_match_count(&ranked), 2);
        assert_eq!(
            (ranked[2].match_kind, ranked[4].match_kind),
            (super::MatchKind::WholeWord, super::MatchKind::Substring)
        );
        let exact_only = super::matches_in_tsv_with_options(&rows, "Save", true);
        assert_eq!(exact_only.len(), 2);
        assert!(exact_only.iter().all(|m| m.standalone));
    }

    #[test]
    fn ocr_polarity_dedup_punctuation_confidence_and_monitor_native_coords_work() {
        let mut img = image::GrayImage::from_pixel(100, 100, image::Luma([245]));
        for y in 0..100 {
            for x in 0..25 {
                img.put_pixel(x, y, image::Luma([25]));
            }
        }
        assert_eq!(super::analyze_polarity(&img), super::ImagePolarity::Mixed);
        // Dark-only image uses histogram normalization cleanly.
        let mut dark = image::GrayImage::from_pixel(64, 64, image::Luma([30]));
        dark.put_pixel(10, 10, image::Luma([230]));
        assert_eq!(super::analyze_polarity(&dark), super::ImagePolarity::Dark);
        let dark_norm = super::preprocess_for_ocr(&dark);
        assert!(dark_norm.get_pixel(0, 0)[0] == 255 && dark_norm.get_pixel(10, 10)[0] < 40);

        let scaled = super::recognised_words_scaled(
            &tsv(&[
                "5\t1\t1\t1\t1\t1\t200\t100\t80\t24\t0.0\tLayers".into(),
                "5\t1\t1\t1\t1\t2\t200\t100\t80\t24\t-1\tNoise".into(),
            ]),
            2.0,
        );
        assert_eq!(scaled.len(), 1);
        assert_eq!(
            (
                scaled[0].confidence,
                scaled[0].left,
                scaled[0].top,
                scaled[0].width,
                scaled[0].height
            ),
            (0.0, 100.0, 50.0, 40.0, 12.0)
        );

        let seam_tile = super::OcrTile {
            x: 0,
            y: 0,
            width: 120,
            height: 100,
        };
        let full_tile = super::OcrTile {
            x: 60,
            y: 0,
            width: 120,
            height: 100,
        };
        let mk_word =
            |w, c| super::recognised_words(&tsv(&[tsv_row(100, 50, w, 12, c, "View")])).remove(0);
        let (w_clip, w_full) = (mk_word(20, 60), mk_word(35, 92));
        let deduped = super::deduplicate_tile_words(vec![
            super::TileWord {
                seam_margin: super::seam_margin_for_word(&w_clip, seam_tile, 200, 100),
                word: w_clip,
            },
            super::TileWord {
                seam_margin: super::seam_margin_for_word(&w_full, full_tile, 200, 100),
                word: w_full,
            },
        ]);
        assert_eq!(deduped.len(), 1);
        assert!((deduped[0].confidence - 92.0).abs() < 0.01);

        let mut mixed = image::GrayImage::from_pixel(400, 120, image::Luma([255]));
        for y in 0..120 {
            for x in 0..240 {
                mixed.put_pixel(x, y, image::Luma([45]));
            }
        }
        for y in 40..68 {
            for x in 4..236 {
                mixed.put_pixel(x, y, image::Luma([152]));
            }
        }
        for y in 48..60 {
            for x in (20..80).filter(|x| x % 4 < 2) {
                mixed.put_pixel(x, y, image::Luma([255]));
            }
        }
        for y in 16..28 {
            for x in (20..80).filter(|x| x % 4 < 2) {
                mixed.put_pixel(x, y, image::Luma([225]));
            }
        }
        let norm = super::preprocess_for_ocr(&mixed);
        assert!(
            norm.get_pixel(10, 10)[0] >= 245
                && norm.get_pixel(28, 22)[0] < 40
                && norm.get_pixel(28, 54)[0] < 120
                && norm.get_pixel(350, 50)[0] >= 245
        );

        let punct_tsv = tsv(&[
            tsv_row(10, 10, 50, 14, 90, "Zoom,"),
            tsv_row(65, 10, 50, 14, 90, "Rotate,"),
        ]);
        let whole = super::matches_in_tsv_with_options(&punct_tsv, "Zoom", false);
        assert_eq!(
            (whole.len(), whole[0].match_kind),
            (1, super::MatchKind::WholeWord)
        );
        assert!(super::matches_in_tsv_with_options(&punct_tsv, "Zoom", true).is_empty());

        let outputs = vec![
            serde_json::json!({"name": "DP-1", "enabled": true, "position": {"x": -1920, "y": 0}, "logical_size": {"width": 1920, "height": 1080}, "scale": 1.5}),
        ];
        assert_eq!(
            super::compute_monitor_native(&outputs, -1820, 100),
            (Some("DP-1".into()), Some(150), Some(150))
        );
    }

    #[test]
    fn compare_patch_images_and_whole_screen_bounds_work() {
        let win = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            20,
            20,
            image::Rgb([240, 240, 240]),
        ));
        assert!(super::compare_patch_images(&win, &win) < 0.05);
        let mut partial_buf = image::RgbImage::from_pixel(20, 20, image::Rgb([240, 240, 240]));
        for y in 0..5 {
            for x in 0..20 {
                partial_buf.put_pixel(x, y, image::Rgb([30, 34, 40]));
            }
        }
        assert!(super::compare_patch_images(&DynamicImage::ImageRgb8(partial_buf), &win) >= 0.05);
        let scaled_desk = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            30,
            30,
            image::Rgb([20, 20, 25]),
        ));
        assert!(super::compare_patch_images(&scaled_desk, &win) > 0.95);

        let outputs = vec![
            serde_json::json!({"name": "LEFT", "enabled": true, "position": {"x": -1280, "y": -200}, "logical_size": {"width": 1280, "height": 1024}}),
            serde_json::json!({"name": "MAIN", "enabled": true, "position": {"x": 0, "y": 0}, "logical_size": {"width": 1920, "height": 1080}}),
            serde_json::json!({"name": "OFF", "enabled": false, "position": {"x": 1920, "y": 0}, "logical_size": {"width": 1920, "height": 1080}}),
        ];
        let shot = super::capture_whole_screen(&blank_png(4800, 1920), &outputs, 1024).unwrap();
        assert_eq!(
            (
                shot.origin_x,
                shot.origin_y,
                shot.screen_width,
                shot.screen_height
            ),
            (-1280, -200, 3200, 1280)
        );
        assert_eq!(shot.screen_point(2400, 960), (320, 440));
        let note = shot.coordinate_note();
        assert!(
            note.contains("3200x1280 screen area whose top-left is absolute (-1280, -200)")
                && note.contains("4800x1920 pixels")
        );
        let fallback = super::capture_whole_screen(&blank_png(800, 600), &[], 1024).unwrap();
        assert_eq!(
            (
                fallback.origin_x,
                fallback.origin_y,
                fallback.screen_width,
                fallback.screen_height
            ),
            (0, 0, 800, 600)
        );
    }
}

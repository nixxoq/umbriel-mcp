use anyhow::{Context, Result, anyhow};
use rmcp::schemars;
use rustix::process::{Pid, Signal, kill_process, set_parent_process_death_signal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const HOST_SESSION_ID: &str = "host";
pub const MAX_VIRTUAL_DESKTOPS: usize = 8;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_POLL: Duration = Duration::from_millis(50);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_POLL: Duration = Duration::from_millis(50);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum VirtualDesktopMode {
    /// Background virtual compositor (`WLR_BACKENDS=headless`), invisible on your physical monitors.
    #[default]
    Headless,
    /// Nested virtual compositor (`WLR_BACKENDS=wayland`) shown in a window on your host desktop.
    Nested,
}

impl VirtualDesktopMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VirtualDesktopMode::Headless => "headless",
            VirtualDesktopMode::Nested => "nested",
        }
    }

    fn default_output_name(self) -> &'static str {
        match self {
            VirtualDesktopMode::Headless => "HEADLESS-1",
            VirtualDesktopMode::Nested => "WL-1",
        }
    }
}

pub struct SessionContext {
    pub id: String,
    pub is_host: bool,
    pub wayland_display: Option<String>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub umbriel_socket: Option<String>,
    pub(crate) detected_protocol: Mutex<Option<crate::ipc::Protocol>>,
    pub(crate) input_lock: crate::input::InputLock,
    pub(crate) pointer: Mutex<Option<crate::input::WaylandPointer>>,
    pub(crate) keyboard: Mutex<Option<crate::keyboard::VirtualKeyboard>>,
    pub(crate) clipboard_owners: Mutex<crate::clipboard::ClipboardOwners>,
    pub watcher: Arc<crate::watching::Watcher>,
    pub recorder: Arc<crate::recording::Recorder>,
}

impl SessionContext {
    pub fn host() -> Arc<Self> {
        static HOST: OnceLock<Arc<SessionContext>> = OnceLock::new();
        Arc::clone(HOST.get_or_init(|| {
            Arc::new(Self {
                id: HOST_SESSION_ID.to_owned(),
                is_host: true,
                wayland_display: None,
                xdg_runtime_dir: None,
                umbriel_socket: None,
                detected_protocol: Mutex::new(None),
                input_lock: crate::input::InputLock::new(),
                pointer: Mutex::new(None),
                keyboard: Mutex::new(None),
                clipboard_owners: Mutex::new(crate::clipboard::ClipboardOwners::default()),
                watcher: Arc::default(),
                recorder: Arc::default(),
            })
        }))
    }

    pub fn for_virtual(
        id: String,
        wayland_display: String,
        xdg_runtime_dir: PathBuf,
        umbriel_socket: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            is_host: false,
            wayland_display: Some(wayland_display),
            xdg_runtime_dir: Some(xdg_runtime_dir),
            umbriel_socket: Some(umbriel_socket),
            detected_protocol: Mutex::new(None),
            input_lock: crate::input::InputLock::new(),
            pointer: Mutex::new(None),
            keyboard: Mutex::new(None),
            clipboard_owners: Mutex::new(crate::clipboard::ClipboardOwners::default()),
            watcher: Arc::default(),
            recorder: Arc::default(),
        })
    }

    pub fn socket_path(&self) -> Result<String> {
        if let Some(socket) = &self.umbriel_socket {
            return Ok(socket.clone());
        }
        if let Ok(explicit) = std::env::var("UMBRIEL_SOCKET") {
            return Ok(explicit);
        }
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
            .context("neither UMBRIEL_SOCKET nor XDG_RUNTIME_DIR is set")?;
        let display = std::env::var("WAYLAND_DISPLAY")
            .unwrap_or_else(|_| crate::wayland_display::resolve_display_name(None, &[]));
        Ok(format!("{runtime_dir}/umbriel-{display}.sock"))
    }

    pub fn connect_wayland(&self) -> Result<wayland_client::Connection> {
        if self.is_host {
            return wayland_client::Connection::connect_to_env()
                .context("cannot connect to Wayland; check WAYLAND_DISPLAY and XDG_RUNTIME_DIR");
        }
        let display = self
            .wayland_display
            .as_deref()
            .ok_or_else(|| anyhow!("virtual desktop {} has no WAYLAND_DISPLAY", self.id))?;
        let socket_path = if Path::new(display).is_absolute() {
            PathBuf::from(display)
        } else {
            let runtime_dir = self
                .xdg_runtime_dir
                .clone()
                .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
                .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
            runtime_dir.join(display)
        };
        let stream = UnixStream::connect(&socket_path).with_context(|| {
            format!(
                "cannot connect to virtual desktop {} Wayland socket at {}",
                self.id,
                socket_path.display()
            )
        })?;
        wayland_client::Connection::from_socket(stream).with_context(|| {
            format!(
                "failed to initialize Wayland connection for virtual desktop {}",
                self.id
            )
        })
    }

    pub fn apply_subprocess_env(&self, command: &mut Command) {
        if self.is_host {
            return;
        }
        if let Some(display) = &self.wayland_display {
            command.env("WAYLAND_DISPLAY", display);
        }
        if let Some(socket) = &self.umbriel_socket {
            command.env("UMBRIEL_SOCKET", socket);
        }
        if let Some(runtime_dir) = &self.xdg_runtime_dir {
            command.env("XDG_RUNTIME_DIR", runtime_dir);
        }
    }

    fn clear_cached_devices(&self) {
        *self
            .pointer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *self
            .keyboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.clipboard_owners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

thread_local! {
    static ACTIVE_SESSION: RefCell<Option<Arc<SessionContext>>> = const { RefCell::new(None) };
}

pub fn current() -> Arc<SessionContext> {
    ACTIVE_SESSION
        .with(|cell| cell.borrow().clone())
        .unwrap_or_else(SessionContext::host)
}

pub fn with_session<R>(session: Arc<SessionContext>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Arc<SessionContext>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE_SESSION.with(|cell| *cell.borrow_mut() = self.0.take());
        }
    }
    let previous = ACTIVE_SESSION.with(|cell| cell.borrow_mut().replace(session));
    let _reset = Reset(previous);
    f()
}

pub fn validate_session_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 32 {
        return Err(anyhow!(
            "virtual desktop name must be 1 to 32 characters long"
        ));
    }
    if trimmed.eq_ignore_ascii_case(HOST_SESSION_ID) {
        return Err(anyhow!(
            "virtual desktop name cannot be {:?}; that name is reserved for the host desktop",
            HOST_SESSION_ID
        ));
    }
    if trimmed.starts_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(anyhow!(
            "virtual desktop name {trimmed:?} may contain only ASCII letters, digits, '-' and '_' \
             and must not start with '-'"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn validate_output_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(anyhow!("output name must be 1 to 64 characters long"));
    }
    if trimmed.starts_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(anyhow!(
            "output name {trimmed:?} may contain only ASCII letters, digits, '-', '_' and '.' \
             and must not start with '-'"
        ));
    }
    Ok(trimmed.to_owned())
}

pub fn validate_output_mode(mode: &str) -> Result<String> {
    let trimmed = mode.trim();
    let (dims, refresh) = match trimmed.split_once('@') {
        Some((dims, hz)) => (dims, Some(hz)),
        None => (trimmed, None),
    };
    let (w_str, h_str) = dims.split_once('x').ok_or_else(|| {
        anyhow!("invalid output mode {trimmed:?}; expected WIDTHxHEIGHT or WIDTHxHEIGHT@HZ (e.g. 1920x1080@60)")
    })?;
    let width: u32 = w_str
        .parse()
        .map_err(|_| anyhow!("invalid width in output mode {trimmed:?}"))?;
    let height: u32 = h_str
        .parse()
        .map_err(|_| anyhow!("invalid height in output mode {trimmed:?}"))?;
    if !(320..=7680).contains(&width) || !(240..=4320).contains(&height) {
        return Err(anyhow!(
            "output resolution {width}x{height} is outside the allowed range (320x240 to 7680x4320)"
        ));
    }
    if let Some(hz_str) = refresh {
        let hz: f64 = hz_str
            .parse()
            .map_err(|_| anyhow!("invalid refresh rate in output mode {trimmed:?}"))?;
        if !hz.is_finite() || !(1.0..=500.0).contains(&hz) {
            return Err(anyhow!(
                "output refresh rate {hz_str} Hz is outside the allowed range (1 to 500 Hz)"
            ));
        }
    }
    Ok(trimmed.to_owned())
}

pub fn minimal_config_toml(mode: VirtualDesktopMode, resolution: Option<&str>) -> String {
    match resolution {
        Some(res) => format!(
            "# minimal umbriel-mcp virtual desktop config\n[output.{:?}]\nmode = {:?}\n",
            mode.default_output_name(),
            res
        ),
        None => "# minimal umbriel-mcp virtual desktop config\n".to_owned(),
    }
}

pub fn parse_startup_endpoints(log: &str) -> (Option<String>, Option<String>) {
    let mut display = None;
    let mut socket = None;
    for line in log.lines() {
        if let Some((_, rest)) = line.split_once("running on WAYLAND_DISPLAY=") {
            let value = rest.trim();
            if !value.is_empty() {
                display = Some(value.to_owned());
            }
        }
        if let Some((_, rest)) = line.split_once("IPC listening on ") {
            let value = rest.trim();
            if !value.is_empty() {
                socket = Some(value.to_owned());
            }
        }
    }
    (display, socket)
}

fn random_hex_suffix() -> String {
    let mut bytes = [0u8; 8];
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return format!("{:016x}", u64::from_ne_bytes(bytes));
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    format!("{:016x}", nanos ^ u64::from(std::process::id()))
}

fn tail_log(path: &Path, max_lines: usize) -> String {
    let Ok(text) = fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn stop_child(child: &mut Child) {
    if child.try_wait().ok().flatten().is_some() {
        return;
    }
    if let Some(pid) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process(pid, Signal::TERM);
    }
    let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
    while Instant::now() < deadline {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        std::thread::sleep(SHUTDOWN_POLL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

struct ChildGuard {
    child: Child,
    temp_dir: PathBuf,
    log_path: PathBuf,
}

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        stop_child(&mut self.child);
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

struct ManagedDesktop {
    context: Arc<SessionContext>,
    guard: ChildGuard,
    mode: VirtualDesktopMode,
    resolution: Option<String>,
}

impl Drop for ManagedDesktop {
    fn drop(&mut self) {
        let _ = self.context.recorder.stop();
        stop_child(&mut self.guard.child);
        self.context.clear_cached_devices();
    }
}

pub struct SessionRegistry {
    host: Arc<SessionContext>,
    managed: Mutex<BTreeMap<String, ManagedDesktop>>,
    next_id: AtomicU64,
}

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            host: SessionContext::host(),
            managed: Mutex::new(BTreeMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn resolve(&self, session_id: Option<&str>) -> Result<Arc<SessionContext>> {
        let id = session_id.map(str::trim).unwrap_or_default();
        if id.is_empty() || id == HOST_SESSION_ID {
            return Ok(Arc::clone(&self.host));
        }
        let mut managed = self
            .managed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let exited = managed
            .get_mut(id)
            .and_then(|desktop| desktop.guard.try_wait().ok().flatten());
        if let Some(status) = exited {
            let dead = managed.remove(id).expect("checked present");
            let detail = tail_log(&dead.guard.log_path, 12);
            return Err(anyhow!(
                "virtual desktop {id:?} exited unexpectedly ({status}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(":\n{detail}")
                }
            ));
        }
        if let Some(desktop) = managed.get(id) {
            return Ok(Arc::clone(&desktop.context));
        }
        let mut available = vec![HOST_SESSION_ID.to_owned()];
        available.extend(managed.keys().cloned());
        Err(anyhow!(
            "no virtual desktop named {id:?}; active sessions: {}",
            available.join(", ")
        ))
    }

    fn allocate_id(&self, requested: Option<&str>) -> Result<String> {
        let mut managed = self
            .managed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        managed.retain(|_, desktop| desktop.guard.try_wait().ok().flatten().is_none());
        if managed.len() >= MAX_VIRTUAL_DESKTOPS {
            return Err(anyhow!(
                "cannot create more than {MAX_VIRTUAL_DESKTOPS} concurrent virtual desktops; \
                 destroy an existing one first"
            ));
        }
        if let Some(name) = requested {
            let valid = validate_session_name(name)?;
            if managed.contains_key(&valid) {
                return Err(anyhow!("a virtual desktop named {valid:?} already exists"));
            }
            return Ok(valid);
        }
        loop {
            let candidate = format!("vd-{}", self.next_id.fetch_add(1, Ordering::Relaxed));
            if !managed.contains_key(&candidate) {
                return Ok(candidate);
            }
        }
    }

    pub fn create_virtual_desktop(
        &self,
        name: Option<&str>,
        mode: VirtualDesktopMode,
        resolution: Option<&str>,
    ) -> Result<Value> {
        let valid_res = resolution.map(validate_output_mode).transpose()?;
        let id = self.allocate_id(name)?;
        if mode == VirtualDesktopMode::Nested
            && std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|v| !v.is_empty())
                .is_none()
        {
            return Err(anyhow!(
                "nested virtual desktop requires a running host Wayland session (WAYLAND_DISPLAY is unset)"
            ));
        }

        let temp_dir =
            std::env::temp_dir().join(format!("umbriel-mcp-vd-{id}-{}", random_hex_suffix()));
        fs::create_dir_all(&temp_dir)
            .with_context(|| format!("cannot create {}", temp_dir.display()))?;
        let _ = fs::set_permissions(&temp_dir, fs::Permissions::from_mode(0o700));

        let config_path = temp_dir.join("config.toml");
        fs::write(
            &config_path,
            minimal_config_toml(mode, valid_res.as_deref()),
        )
        .with_context(|| format!("cannot write {}", config_path.display()))?;

        let log_path = temp_dir.join("umbriel.log");
        let stdout_log = File::create(&log_path)
            .with_context(|| format!("cannot create {}", log_path.display()))?;
        let stderr_log = stdout_log.try_clone()?;

        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| temp_dir.clone());

        let mut command = Command::new("umbriel");
        command
            .arg("-c")
            .arg(&config_path)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env_remove("UMBRIEL_SOCKET")
            .env_remove("DISPLAY")
            .env_remove("XDG_ACTIVATION_TOKEN")
            .env_remove("DESKTOP_STARTUP_ID")
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_log))
            .stderr(Stdio::from(stderr_log));
        match mode {
            VirtualDesktopMode::Headless => {
                command
                    .env("WLR_BACKENDS", "headless")
                    .env("WLR_LIBINPUT_NO_DEVICES", "1")
                    .env_remove("WAYLAND_DISPLAY");
            }
            VirtualDesktopMode::Nested => {
                command.env("WLR_BACKENDS", "wayland");
            }
        }
        unsafe {
            command.pre_exec(|| {
                set_parent_process_death_signal(Some(Signal::TERM)).map_err(std::io::Error::from)
            });
        }

        let child = crate::recording::spawn_tied_to_this_server(command).map_err(|cause| {
            let _ = fs::remove_dir_all(&temp_dir);
            anyhow!("cannot start umbriel virtual desktop ({cause}); is umbriel on PATH?")
        })?;
        let mut guard = ChildGuard {
            child,
            temp_dir,
            log_path,
        };

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let (wayland_display, umbriel_socket) = loop {
            if let Some(status) = guard.try_wait()? {
                let detail = tail_log(&guard.log_path, 20);
                return Err(anyhow!(
                    "umbriel virtual desktop {id:?} exited during startup ({status}):\n{detail}"
                ));
            }
            let log_text = fs::read_to_string(&guard.log_path).unwrap_or_default();
            if let (Some(display), Some(socket)) = parse_startup_endpoints(&log_text)
                && Path::new(&socket).exists()
            {
                break (display, socket);
            }
            if Instant::now() >= deadline {
                let detail = tail_log(&guard.log_path, 20);
                return Err(anyhow!(
                    "timed out waiting for virtual desktop {id:?} to start:\n{detail}"
                ));
            }
            std::thread::sleep(STARTUP_POLL);
        };

        let context = SessionContext::for_virtual(
            id.clone(),
            wayland_display.clone(),
            runtime_dir,
            umbriel_socket.clone(),
        );
        let outputs = with_session(Arc::clone(&context), || {
            let outputs = crate::ipc::query("outputs")?;
            // Umbriel 1.1.0 swallows the very first virtual pointer button event on a brand-new
            // empty seat; priming it once on the empty desktop ensures the first real click lands.
            let _ = crate::input::click_at(
                Some((0, 0)),
                "left",
                false,
                &crate::keyboard::HeldKeys::default(),
                || false,
            );
            Ok::<_, anyhow::Error>(outputs)
        })
        .with_context(|| format!("virtual desktop {id:?} started but IPC probe failed"))?;
        let pid = guard.pid();

        let mut managed = self
            .managed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        managed.retain(|_, desktop| desktop.guard.try_wait().ok().flatten().is_none());
        if managed.len() >= MAX_VIRTUAL_DESKTOPS {
            return Err(anyhow!(
                "cannot create more than {MAX_VIRTUAL_DESKTOPS} concurrent virtual desktops"
            ));
        }
        if managed.contains_key(&id) {
            return Err(anyhow!("a virtual desktop named {id:?} already exists"));
        }
        managed.insert(
            id.clone(),
            ManagedDesktop {
                context,
                guard,
                mode,
                resolution: valid_res.clone(),
            },
        );
        Ok(json!({
            "session_id": id,
            "mode": mode.as_str(),
            "pid": pid,
            "wayland_display": wayland_display,
            "umbriel_socket": umbriel_socket,
            "resolution": valid_res,
            "outputs": outputs,
        }))
    }

    pub fn destroy_virtual_desktop(&self, session_id: &str) -> Result<Value> {
        let id = session_id.trim();
        if id.is_empty() || id.eq_ignore_ascii_case(HOST_SESSION_ID) {
            return Err(anyhow!(
                "cannot destroy the {HOST_SESSION_ID:?} desktop session"
            ));
        }
        let desktop = {
            let mut managed = self
                .managed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            managed.remove(id).ok_or_else(|| {
                let mut available = vec![HOST_SESSION_ID.to_owned()];
                available.extend(managed.keys().cloned());
                anyhow!(
                    "no virtual desktop named {id:?}; active sessions: {}",
                    available.join(", ")
                )
            })?
        };
        let pid = desktop.guard.pid();
        drop(desktop);
        Ok(json!({
            "destroyed": true,
            "session_id": id,
            "pid": pid,
        }))
    }

    pub fn list(&self) -> Value {
        let mut sessions = vec![json!({
            "session_id": HOST_SESSION_ID,
            "is_host": true,
            "alive": true,
            "wayland_display": std::env::var("WAYLAND_DISPLAY").ok(),
            "umbriel_socket": self.host.socket_path().ok(),
        })];
        struct SessionSnapshot {
            id: String,
            ctx: Arc<SessionContext>,
            mode: VirtualDesktopMode,
            pid: u32,
            resolution: Option<String>,
            alive: bool,
        }
        let snapshots: Vec<SessionSnapshot> = {
            let mut managed = self
                .managed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut out = Vec::new();
            let mut dead = Vec::new();
            for (id, desktop) in managed.iter_mut() {
                let alive = desktop.guard.try_wait().ok().flatten().is_none();
                if !alive {
                    dead.push(id.clone());
                }
                out.push(SessionSnapshot {
                    id: id.clone(),
                    ctx: Arc::clone(&desktop.context),
                    mode: desktop.mode,
                    pid: desktop.guard.pid(),
                    resolution: desktop.resolution.clone(),
                    alive,
                });
            }
            for id in dead {
                managed.remove(&id);
            }
            out
        };
        for snap in snapshots {
            let outputs = if snap.alive {
                with_session(Arc::clone(&snap.ctx), || crate::ipc::listed("outputs"))
            } else {
                Vec::new()
            };
            sessions.push(json!({
                "session_id": snap.id,
                "is_host": false,
                "alive": snap.alive,
                "mode": snap.mode.as_str(),
                "pid": snap.pid,
                "wayland_display": snap.ctx.wayland_display,
                "umbriel_socket": snap.ctx.umbriel_socket,
                "resolution": snap.resolution,
                "output_count": outputs.len(),
            }));
        }
        json!({ "sessions": sessions })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn validates_session_output_and_mode_inputs() {
        assert_eq!(validate_session_name("vd-1").unwrap(), "vd-1");
        assert_eq!(validate_session_name("agent_a").unwrap(), "agent_a");
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("host").is_err());
        assert!(validate_session_name("HOST").is_err());
        assert!(validate_session_name("-bad").is_err());
        assert!(validate_session_name("a/b").is_err());

        assert_eq!(validate_output_name("stream-1").unwrap(), "stream-1");
        assert_eq!(validate_output_name("DP.1").unwrap(), "DP.1");
        assert!(validate_output_name("").is_err());
        assert!(validate_output_name("-bad").is_err());
        assert!(validate_output_name("bad name").is_err());

        assert_eq!(
            validate_output_mode("1920x1080@60").unwrap(),
            "1920x1080@60"
        );
        assert_eq!(validate_output_mode("1280x720").unwrap(), "1280x720");
        assert_eq!(
            validate_output_mode("2560x1440@120.5").unwrap(),
            "2560x1440@120.5"
        );
        assert!(validate_output_mode("100x100").is_err());
        assert!(validate_output_mode("1920x1080@0").is_err());
        assert!(validate_output_mode("1920x1080@999").is_err());
        assert!(validate_output_mode("1920x1080@NaN").is_err());
        assert!(validate_output_mode("bad").is_err());
    }

    #[test]
    fn parses_umbriel_startup_log_lines() {
        let log = "\
11:45:18.005 [INF] [server] running on WAYLAND_DISPLAY=wayland-3\n\
11:45:18.006 [INF] [ipc] IPC listening on /run/user/1000/umbriel-wayland-3.sock\n";
        assert_eq!(
            parse_startup_endpoints(log),
            (
                Some("wayland-3".to_owned()),
                Some("/run/user/1000/umbriel-wayland-3.sock".to_owned())
            )
        );
        assert_eq!(parse_startup_endpoints("starting..."), (None, None));
    }

    #[test]
    fn minimal_config_targets_expected_output_per_mode() {
        assert!(
            minimal_config_toml(VirtualDesktopMode::Headless, Some("1920x1080@60"))
                .contains("[output.\"HEADLESS-1\"]\nmode = \"1920x1080@60\"")
        );
        assert!(
            minimal_config_toml(VirtualDesktopMode::Nested, Some("1280x720@60"))
                .contains("[output.\"WL-1\"]\nmode = \"1280x720@60\"")
        );
        assert!(!minimal_config_toml(VirtualDesktopMode::Headless, None).contains("[output."));
    }

    #[test]
    fn registry_rejects_destroying_host_and_unknown_sessions() {
        let reg = SessionRegistry::new();
        assert!(reg.resolve(None).unwrap().is_host);
        assert!(reg.resolve(Some("host")).unwrap().is_host);
        let err = reg.resolve(Some("missing")).err().unwrap().to_string();
        assert!(err.contains("missing") && err.contains("host"));
        assert!(reg.destroy_virtual_desktop("host").is_err());
        assert!(reg.destroy_virtual_desktop("missing").is_err());
    }

    #[test]
    fn independent_sessions_do_not_block_each_others_input_locks() {
        let a = SessionContext::for_virtual(
            "vd-a".into(),
            "wayland-a".into(),
            PathBuf::from("/tmp"),
            "/tmp/umbriel-wayland-a.sock".into(),
        );
        let b = SessionContext::for_virtual(
            "vd-b".into(),
            "wayland-b".into(),
            PathBuf::from("/tmp"),
            "/tmp/umbriel-wayland-b.sock".into(),
        );
        let _guard_a = a.input_lock.acquire(&|| false).unwrap();
        let acquired_b = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&acquired_b);
        let b_clone = Arc::clone(&b);
        std::thread::spawn(move || {
            with_session(b_clone, || {
                let active = current();
                let _g = active.input_lock.acquire(&|| false).unwrap();
                flag.store(true, Ordering::SeqCst);
            });
        })
        .join()
        .unwrap();
        assert!(acquired_b.load(Ordering::SeqCst));
    }
}

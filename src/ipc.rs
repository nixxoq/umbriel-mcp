use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

fn bounded_timeout(deadline: Option<Instant>) -> Result<Duration> {
    match deadline {
        Some(limit) => {
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("operation timed out"));
            }
            Ok(remaining.min(REPLY_TIMEOUT))
        }
        None => Ok(REPLY_TIMEOUT),
    }
}

pub fn socket_path() -> Result<String> {
    crate::session::current().socket_path()
}

fn request_with_deadline(payload: Value, deadline: Option<Instant>) -> Result<Value> {
    let timeout = bounded_timeout(deadline)?;
    let path = socket_path()?;
    let stream = UnixStream::connect(&path)
        .with_context(|| format!("cannot reach umbriel at {path}; is the compositor running?"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut outgoing = stream.try_clone()?;
    writeln!(outgoing, "{payload}")?;
    outgoing.flush()?;

    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let reply: Value =
        serde_json::from_str(&line).with_context(|| format!("unparseable reply: {line}"))?;

    if let Some(failure) = reply.get("err") {
        let detail = failure
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| failure.to_string());
        return Err(anyhow!("umbriel rejected the request: {detail}"));
    }
    reply
        .get("ok")
        .cloned()
        .ok_or_else(|| anyhow!("reply carried neither ok nor err: {line}"))
}

fn request(payload: Value) -> Result<Value> {
    request_with_deadline(payload, None)
}

pub fn query_until(command: &str, deadline: Option<Instant>) -> Result<Value> {
    request_with_deadline(json!({ "cmd": command }), deadline)
}

pub fn query(command: &str) -> Result<Value> {
    query_until(command, None)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    TypedActions,
    NameColonArgument,
}

fn is_unknown_command(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("unknown command")
}

pub fn detect_protocol() -> Result<Protocol> {
    match request(json!({ "cmd": "action" })) {
        Err(error) if is_unknown_command(&error) => Ok(Protocol::NameColonArgument),
        Err(error) if format!("{error:#}").contains("umbriel rejected") => {
            Ok(Protocol::TypedActions)
        }
        Err(error) => Err(error),
        Ok(_) => Ok(Protocol::TypedActions),
    }
}

pub fn create_virtual_output(name: &str, mode: Option<&str>) -> Result<Value> {
    let valid_name = crate::session::validate_output_name(name)?;
    let mut args = vec![valid_name];
    if let Some(m) = mode {
        args.push(crate::session::validate_output_mode(m)?);
    }
    request(json!({ "cmd": "output-create", "args": args }))
}

pub fn destroy_virtual_output(name: &str) -> Result<()> {
    let valid_name = crate::session::validate_output_name(name)?;
    request(json!({ "cmd": "output-destroy", "args": [valid_name] })).map(|_| ())
}

fn protocol() -> Result<Protocol> {
    let session = crate::session::current();
    let mut detected = session
        .detected_protocol
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(protocol) = *detected {
        return Ok(protocol);
    }
    let protocol = detect_protocol()?;
    *detected = Some(protocol);
    Ok(protocol)
}

fn forget_protocol() {
    let session = crate::session::current();
    *session
        .detected_protocol
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

fn umbriel_version() -> String {
    std::process::Command::new("umbriel")
        .arg("--version")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "version unknown".to_owned())
}

fn protocol_mismatch(error: anyhow::Error) -> anyhow::Error {
    anyhow!(
        "{error:#}. This Umbriel ({}) does not accept the action request umbriel-mcp {} sent, \
         so its IPC protocol has changed. Run `umbriel-mcp update`; if the newest umbriel-mcp \
         still fails, report it at https://github.com/dot-ASH/umbriel-mcp/issues.",
        umbriel_version(),
        env!("CARGO_PKG_VERSION")
    )
}

fn with_protocol(send: impl Fn(Protocol) -> Result<()>) -> Result<()> {
    match send(protocol()?) {
        Err(error) if is_unknown_command(&error) => {
            forget_protocol();
            send(protocol()?).map_err(|error| {
                if is_unknown_command(&error) {
                    protocol_mismatch(error)
                } else {
                    error
                }
            })
        }
        other => other,
    }
}

pub fn perform_until(
    action: &crate::actions::CompositorAction,
    deadline: Option<Instant>,
) -> Result<()> {
    with_protocol(|protocol| {
        match protocol {
            Protocol::TypedActions => request_with_deadline(action.typed_request(), deadline),
            Protocol::NameColonArgument => request_with_deadline(
                json!({ "cmd": "msg", "arg": action.legacy_text() }),
                deadline,
            ),
        }
        .map(|_| ())
    })
}

pub fn perform(action: &crate::actions::CompositorAction) -> Result<()> {
    perform_until(action, None)
}

pub fn run_umbriel_subcommand(args: &[String]) -> Result<String> {
    let mut command = std::process::Command::new("umbriel");
    crate::session::current().apply_subprocess_env(&mut command);
    let output = command
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|cause| {
            anyhow!("cannot run the umbriel command ({cause}); is Umbriel installed and on PATH?")
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !output.status.success() {
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(anyhow!("umbriel rejected the request: {detail}"));
    }
    Ok(stdout)
}

fn run_through_umbriel_command(words: &[String]) -> Result<()> {
    let mut args = Vec::with_capacity(words.len() + 1);
    args.push("msg".to_owned());
    args.extend_from_slice(words);
    run_umbriel_subcommand(&args).map(|_| ())
}

pub fn perform_text(action: &str) -> Result<()> {
    with_protocol(|protocol| match protocol {
        Protocol::TypedActions => {
            run_through_umbriel_command(&crate::actions::words_for_command_line(action)?)
        }
        Protocol::NameColonArgument => request(json!({
            "cmd": "msg",
            "arg": crate::actions::legacy_text_for(action)?
        }))
        .map(|_| ()),
    })
}

pub fn focused_window() -> Result<Value> {
    match query("focused-window") {
        Err(error) if format!("{error:#}").contains("no focused window") => Ok(Value::Null),
        other => other,
    }
}

pub fn windows_until(deadline: Option<Instant>) -> Result<Vec<Value>> {
    Ok(query_until("windows", deadline)?
        .as_array()
        .cloned()
        .unwrap_or_default())
}

pub fn windows() -> Result<Vec<Value>> {
    windows_until(None)
}

pub struct WindowPlacement {
    pub geometry: String,
    pub origin: (i64, i64),
    pub size: (i64, i64),
    pub shown_on_screen: bool,
    pub on_screen: crate::placement::OnScreen,
    pub output_area: Option<crate::placement::Rect>,
    pub output: Option<String>,
    pub workspace_layout: Option<String>,
    pub drawn_over: Vec<crate::placement::Covering>,
    pub title: Option<String>,
}

pub fn listed_until(command: &str, deadline: Option<Instant>) -> Vec<Value> {
    query_until(command, deadline)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

pub fn listed(command: &str) -> Vec<Value> {
    listed_until(command, None)
}

pub fn window_placement_until(
    window_id: &str,
    deadline: Option<Instant>,
) -> Result<WindowPlacement> {
    let all_windows = windows_until(deadline)?;
    let matching = all_windows
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(window_id))
        .cloned()
        .ok_or_else(|| anyhow!("no window with id {window_id}"))?;
    let outputs = listed_until("outputs", deadline);
    let on_screen = crate::placement::on_screen(&matching, &outputs);
    let output_area = matching
        .get("output")
        .and_then(Value::as_str)
        .and_then(|name| crate::placement::output_rect(&outputs, name));
    let drawn_over = crate::placement::things_drawn_over(
        &matching,
        &all_windows,
        &listed_until("layers", deadline),
    );
    let text_of =
        |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
    let workspace_layout = listed_until("workspaces", deadline)
        .iter()
        .find(|workspace| workspace.get("id") == matching.get("workspace"))
        .and_then(|workspace| text_of(workspace, "layout"));

    let number = |key: &str| -> Result<i64> {
        matching
            .get(key)
            .and_then(Value::as_i64)
            .ok_or_else(|| anyhow!("window {window_id} has no {key}"))
    };
    let (x, y) = (number("x")?, number("y")?);
    let (width, height) = (number("w")?, number("h")?);
    Ok(WindowPlacement {
        geometry: format!("{x},{y} {width}x{height}"),
        origin: (x, y),
        size: (width, height),
        shown_on_screen: on_screen.any_part_shown(),
        on_screen,
        output_area,
        output: text_of(&matching, "output"),
        workspace_layout,
        drawn_over,
        title: matching
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

pub fn window_placement(window_id: &str) -> Result<WindowPlacement> {
    window_placement_until(window_id, None)
}

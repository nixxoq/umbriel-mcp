use anyhow::{Context, Result, anyhow};
use rustix::process::{Pid, Signal, kill_process as raw_kill_process};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use zbus::zvariant::{OwnedValue, Value as ZValue};

const DBUS_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_PROCESS_LIMIT: usize = 50;
const MAX_PROCESS_LIMIT: usize = 200;

fn run_wpctl(args: &[&str]) -> Result<String> {
    let output = Command::new("wpctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|cause| anyhow!("cannot run wpctl ({cause}); install wireplumber"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if !output.status.success() {
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(anyhow!("wpctl {} failed: {detail}", args.join(" ")));
    }
    Ok(stdout)
}

pub fn parse_wpctl_volume(output: &str) -> Option<(f64, bool)> {
    let rest = output.trim().strip_prefix("Volume:")?.trim();
    let mut parts = rest.split_whitespace();
    let vol: f64 = parts.next()?.parse().ok()?;
    let muted = rest.contains("[MUTED]");
    Some((vol, muted))
}

pub fn resolve_audio_target(target: Option<&str>) -> Result<String> {
    let raw = target
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("sink");
    match raw.to_ascii_lowercase().as_str() {
        "sink" | "output" | "@default_audio_sink@" => Ok("@DEFAULT_AUDIO_SINK@".to_owned()),
        "source" | "input" | "mic" | "@default_audio_source@" => {
            Ok("@DEFAULT_AUDIO_SOURCE@".to_owned())
        }
        _ if raw.chars().all(|c| c.is_ascii_digit()) => Ok(raw.to_owned()),
        _ => Err(anyhow!(
            "invalid audio target {raw:?}; expected \"sink\", \"source\", or a numeric PipeWire node id"
        )),
    }
}

pub fn audio_status() -> Result<Value> {
    let status_text = run_wpctl(&["status"])?;
    let sink_raw = run_wpctl(&["get-volume", "@DEFAULT_AUDIO_SINK@"]).ok();
    let source_raw = run_wpctl(&["get-volume", "@DEFAULT_AUDIO_SOURCE@"]).ok();
    let fmt_vol = |raw: Option<String>| -> Value {
        match raw.as_deref().and_then(parse_wpctl_volume) {
            Some((v, muted)) => json!({
                "volume": v,
                "volume_percent": (v * 100.0).round() as u32,
                "muted": muted,
            }),
            None => Value::Null,
        }
    };
    Ok(json!({
        "default_sink": fmt_vol(sink_raw),
        "default_source": fmt_vol(source_raw),
        "status": status_text,
    }))
}

pub fn audio_set_volume(target: Option<&str>, volume_percent: u32) -> Result<Value> {
    if volume_percent > 150 {
        return Err(anyhow!(
            "volume_percent {volume_percent} is out of range (0 to 150)"
        ));
    }
    let resolved = resolve_audio_target(target)?;
    let arg = format!("{volume_percent}%");
    run_wpctl(&["set-volume", &resolved, &arg])?;
    let after = run_wpctl(&["get-volume", &resolved]).ok();
    let parsed = after.as_deref().and_then(parse_wpctl_volume);
    Ok(json!({
        "target": resolved,
        "volume_percent": parsed.map(|(v, _)| (v * 100.0).round() as u32).unwrap_or(volume_percent),
        "muted": parsed.map(|(_, m)| m),
    }))
}

pub fn audio_set_mute(target: Option<&str>, mode: &str) -> Result<Value> {
    let resolved = resolve_audio_target(target)?;
    let arg = match mode {
        "mute" => "1",
        "unmute" => "0",
        "toggle_mute" => "toggle",
        other => return Err(anyhow!("unknown mute mode {other:?}")),
    };
    run_wpctl(&["set-mute", &resolved, arg])?;
    let after = run_wpctl(&["get-volume", &resolved]).ok();
    let parsed = after.as_deref().and_then(parse_wpctl_volume);
    Ok(json!({
        "target": resolved,
        "volume_percent": parsed.map(|(v, _)| (v * 100.0).round() as u32),
        "muted": parsed.map(|(_, m)| m),
    }))
}

pub fn audio_set_default(node_id: u32) -> Result<Value> {
    let id = node_id.to_string();
    run_wpctl(&["set-default", &id])?;
    Ok(json!({ "default_node_id": node_id }))
}

async fn dbus_proxy<'a>(
    conn: &'a zbus::Connection,
    dest: &'a str,
    path: &'a str,
    iface: &'a str,
) -> Result<zbus::Proxy<'a>> {
    zbus::proxy::Builder::new(conn)
        .destination(dest)?
        .path(path)?
        .interface(iface)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(Into::into)
}

fn owned_val_to_str(val: &OwnedValue) -> Option<String> {
    match val.downcast_ref::<zbus::zvariant::Str<'_>>() {
        Ok(s) => Some(s.to_string()),
        Err(_) => None,
    }
}

async fn list_mpris_buses(conn: &zbus::Connection) -> Result<Vec<String>> {
    let dbus = dbus_proxy(
        conn,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    let names: Vec<String> = dbus.call("ListNames", &()).await?;
    let mut players: Vec<String> = names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
        .collect();
    players.sort();
    Ok(players)
}

fn filter_players(players: Vec<String>, selector: Option<&str>) -> Vec<String> {
    match selector.map(str::trim).filter(|s| !s.is_empty()) {
        None => players,
        Some(want) => {
            let low = want.to_ascii_lowercase();
            players
                .into_iter()
                .filter(|bus| {
                    let short = bus
                        .strip_prefix("org.mpris.MediaPlayer2.")
                        .unwrap_or(bus)
                        .to_ascii_lowercase();
                    bus.to_ascii_lowercase() == low || short == low || short.contains(&low)
                })
                .collect()
        }
    }
}

pub async fn media_status(player_filter: Option<&str>) -> Result<Value> {
    tokio::time::timeout(DBUS_TIMEOUT, async {
        let conn = zbus::Connection::session()
            .await
            .context("cannot connect to D-Bus session bus")?;
        let buses = filter_players(list_mpris_buses(&conn).await?, player_filter);
        let mut results = Vec::new();
        for bus in buses {
            let props_proxy = dbus_proxy(
                &conn,
                &bus,
                "/org/mpris/MediaPlayer2",
                "org.freedesktop.DBus.Properties",
            )
            .await?;
            let props: HashMap<String, OwnedValue> = props_proxy
                .call("GetAll", &("org.mpris.MediaPlayer2.Player",))
                .await
                .unwrap_or_default();
            let status = props.get("PlaybackStatus").and_then(owned_val_to_str);
            let volume = props
                .get("Volume")
                .and_then(|v| v.downcast_ref::<f64>().ok());
            let position_us = props
                .get("Position")
                .and_then(|v| v.downcast_ref::<i64>().ok());
            let mut title = None;
            let mut artists = None;
            let mut album = None;
            if let Some(meta_val) = props.get("Metadata")
                && let Ok(dict) = meta_val.downcast_ref::<zbus::zvariant::Dict<'_, '_>>()
            {
                for (k, v) in dict.iter() {
                    let Ok(key) = k.downcast_ref::<zbus::zvariant::Str<'_>>() else {
                        continue;
                    };
                    match key.as_str() {
                        "xesam:title" => {
                            if let Ok(s) = v.downcast_ref::<zbus::zvariant::Str<'_>>() {
                                title = Some(s.to_string());
                            }
                        }
                        "xesam:album" => {
                            if let Ok(s) = v.downcast_ref::<zbus::zvariant::Str<'_>>() {
                                album = Some(s.to_string());
                            }
                        }
                        "xesam:artist" => {
                            if let Ok(arr) = v.downcast_ref::<zbus::zvariant::Array<'_>>() {
                                let list: Vec<String> = arr
                                    .iter()
                                    .filter_map(|item| {
                                        item.downcast_ref::<zbus::zvariant::Str<'_>>()
                                            .ok()
                                            .map(|s| s.to_string())
                                    })
                                    .collect();
                                artists = Some(list);
                            }
                        }
                        _ => {}
                    }
                }
            }
            let short = bus.strip_prefix("org.mpris.MediaPlayer2.").unwrap_or(&bus);
            results.push(json!({
                "player": short,
                "bus_name": bus,
                "status": status,
                "title": title,
                "artists": artists,
                "album": album,
                "position_us": position_us,
                "volume": volume,
            }));
        }
        Ok(json!({
            "untrusted_application_data": true,
            "players": results,
        }))
    })
    .await
    .map_err(|_| anyhow!("MPRIS D-Bus query timed out"))?
}

pub async fn media_command(
    action: &str,
    player_filter: Option<&str>,
    offset_us: Option<i64>,
) -> Result<Value> {
    tokio::time::timeout(DBUS_TIMEOUT, async {
        let conn = zbus::Connection::session()
            .await
            .context("cannot connect to D-Bus session bus")?;
        let buses = filter_players(list_mpris_buses(&conn).await?, player_filter);
        let target = buses.first().cloned().ok_or_else(|| match player_filter {
            Some(p) => anyhow!("no active MPRIS media player matching {p:?}"),
            None => anyhow!("no active MPRIS media player found"),
        })?;
        let proxy = dbus_proxy(
            &conn,
            &target,
            "/org/mpris/MediaPlayer2",
            "org.mpris.MediaPlayer2.Player",
        )
        .await?;
        match action {
            "play" => proxy.call::<_, _, ()>("Play", &()).await?,
            "pause" => proxy.call::<_, _, ()>("Pause", &()).await?,
            "play_pause" => proxy.call::<_, _, ()>("PlayPause", &()).await?,
            "stop" => proxy.call::<_, _, ()>("Stop", &()).await?,
            "next" => proxy.call::<_, _, ()>("Next", &()).await?,
            "previous" => proxy.call::<_, _, ()>("Previous", &()).await?,
            "seek" => {
                let delta = offset_us
                    .ok_or_else(|| anyhow!("media_control(action=\"seek\") requires offset_us"))?;
                proxy.call::<_, _, ()>("Seek", &(delta,)).await?;
            }
            other => return Err(anyhow!("unknown media_control action {other:?}")),
        }
        let short = target
            .strip_prefix("org.mpris.MediaPlayer2.")
            .unwrap_or(&target);
        Ok(json!({
            "player": short,
            "action": action,
            "ok": true,
        }))
    })
    .await
    .map_err(|_| anyhow!("MPRIS D-Bus command timed out"))?
}

pub async fn send_notification(
    summary: &str,
    body: Option<&str>,
    urgency: Option<&str>,
    timeout_ms: Option<i32>,
    app_name: Option<&str>,
) -> Result<Value> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(anyhow!("notification summary must not be empty"));
    }
    let urgency_byte: u8 = match urgency.map(str::trim).unwrap_or("normal") {
        "low" => 0,
        "normal" => 1,
        "critical" => 2,
        other => {
            return Err(anyhow!(
                "unknown urgency {other:?}; expected low, normal, or critical"
            ));
        }
    };
    let expire = timeout_ms.unwrap_or(-1);
    if !(-1..=600_000).contains(&expire) {
        return Err(anyhow!(
            "timeout_ms must be -1 (default), 0 (never), or 1 to 600000"
        ));
    }
    let app = app_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("umbriel-mcp");
    let body_text = body.unwrap_or("");

    tokio::time::timeout(DBUS_TIMEOUT, async {
        let conn = zbus::Connection::session()
            .await
            .context("cannot connect to D-Bus session bus")?;
        let proxy = dbus_proxy(
            &conn,
            "org.freedesktop.Notifications",
            "/org/freedesktop/Notifications",
            "org.freedesktop.Notifications",
        )
        .await
        .context("desktop notification daemon (org.freedesktop.Notifications) is unavailable")?;
        let mut hints: HashMap<&str, ZValue<'_>> = HashMap::new();
        hints.insert("urgency", ZValue::U8(urgency_byte));
        let empty_actions: Vec<&str> = Vec::new();
        let id: u32 = proxy
            .call(
                "Notify",
                &(
                    app,
                    0u32,
                    "",
                    summary,
                    body_text,
                    empty_actions,
                    hints,
                    expire,
                ),
            )
            .await
            .context("org.freedesktop.Notifications.Notify failed")?;
        Ok(json!({
            "notification_id": id,
            "summary": summary,
            "app_name": app,
        }))
    })
    .await
    .map_err(|_| anyhow!("notification D-Bus request timed out"))?
}

pub fn validate_open_uri(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        return Err(anyhow!(
            "uri must be a non-empty single-line URI or file path"
        ));
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with("file://")
    {
        return Ok(trimmed.to_owned());
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = std::env::var("HOME").context("HOME is not set, cannot expand ~/")?;
        format!("{home}/{rest}")
    } else {
        trimmed.to_owned()
    };
    if !Path::new(&expanded).is_absolute() {
        return Err(anyhow!(
            "uri {trimmed:?} must start with http://, https://, mailto:, file://, or be an absolute path"
        ));
    }
    if !Path::new(&expanded).exists() {
        return Err(anyhow!("path {expanded:?} does not exist"));
    }
    Ok(expanded)
}

pub fn open_uri(uri: &str) -> Result<()> {
    let valid = validate_open_uri(uri)?;
    Command::new("xdg-open")
        .arg(&valid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|cause| anyhow!("cannot run xdg-open ({cause}); install xdg-utils"))?;
    Ok(())
}

pub fn parse_proc_stat_ppid_state(stat: &str) -> Option<(char, i32)> {
    let after_comm = stat.rsplit_once(')')?.1.trim();
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let ppid: i32 = fields.next()?.parse().ok()?;
    Some((state, ppid))
}

pub fn process_comm(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub fn list_processes(filter: Option<&str>, limit: Option<usize>) -> Result<Value> {
    let needle = filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let max_entries = limit
        .unwrap_or(DEFAULT_PROCESS_LIMIT)
        .clamp(1, MAX_PROCESS_LIMIT);

    let mut entries: Vec<(u32, Value)> = Vec::new();
    for entry in fs::read_dir("/proc").context("cannot read /proc")? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let comm = process_comm(pid).unwrap_or_default();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .map(|raw| {
                raw.split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default();
        if let Some(ref q) = needle
            && !comm.to_lowercase().contains(q)
            && !cmdline.to_lowercase().contains(q)
        {
            continue;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let (state, ppid) = parse_proc_stat_ppid_state(&stat).unwrap_or(('?', 0));
        let cmd_preview: String = cmdline.chars().take(240).collect();
        entries.push((
            pid,
            json!({
                "pid": pid,
                "ppid": ppid,
                "state": state.to_string(),
                "name": comm,
                "cmdline": cmd_preview,
            }),
        ));
    }
    entries.sort_by_key(|(pid, _)| *pid);
    let total_matched = entries.len();
    let processes: Vec<Value> = entries
        .into_iter()
        .take(max_entries)
        .map(|(_, v)| v)
        .collect();
    Ok(json!({
        "untrusted_application_data": true,
        "total_matched": total_matched,
        "returned": processes.len(),
        "processes": processes,
    }))
}

pub fn parse_signal(signal: Option<&str>) -> Result<(&'static str, Signal)> {
    let raw = signal
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("TERM")
        .to_ascii_uppercase();
    let stripped = raw.strip_prefix("SIG").unwrap_or(&raw);
    match stripped {
        "TERM" => Ok(("TERM", Signal::TERM)),
        "INT" => Ok(("INT", Signal::INT)),
        "HUP" => Ok(("HUP", Signal::HUP)),
        "KILL" => Ok(("KILL", Signal::KILL)),
        "STOP" => Ok(("STOP", Signal::STOP)),
        "CONT" => Ok(("CONT", Signal::CONT)),
        other => Err(anyhow!(
            "unsupported signal {other:?}; expected TERM, INT, HUP, KILL, STOP, or CONT"
        )),
    }
}

pub fn validate_kill_target(pid: u32) -> Result<String> {
    if pid <= 1 {
        return Err(anyhow!("refusing to signal PID {pid}"));
    }
    if pid == std::process::id() {
        return Err(anyhow!("refusing to signal umbriel-mcp itself (PID {pid})"));
    }
    let comm = process_comm(pid).ok_or_else(|| anyhow!("no running process with PID {pid}"))?;
    Ok(comm)
}

pub fn send_process_signal(pid: u32, signal: Option<&str>) -> Result<Value> {
    let name = validate_kill_target(pid)?;
    let (sig_name, sig) = parse_signal(signal)?;
    let raw_pid = Pid::from_raw(i32::try_from(pid).map_err(|_| anyhow!("PID {pid} out of range"))?)
        .ok_or_else(|| anyhow!("invalid PID {pid}"))?;
    raw_kill_process(raw_pid, sig)
        .map_err(|err| anyhow!("failed to send SIG{sig_name} to PID {pid} ({name}): {err}"))?;
    Ok(json!({
        "pid": pid,
        "name": name,
        "signal": sig_name,
        "sent": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wpctl_volume_and_resolves_targets() {
        assert_eq!(parse_wpctl_volume("Volume: 0.65"), Some((0.65, false)));
        assert_eq!(
            parse_wpctl_volume("Volume: 0.00 [MUTED]"),
            Some((0.0, true))
        );
        assert_eq!(resolve_audio_target(None).unwrap(), "@DEFAULT_AUDIO_SINK@");
        assert_eq!(
            resolve_audio_target(Some("source")).unwrap(),
            "@DEFAULT_AUDIO_SOURCE@"
        );
        assert_eq!(resolve_audio_target(Some("42")).unwrap(), "42");
        assert!(resolve_audio_target(Some("bad-target")).is_err());
    }

    #[test]
    fn validates_uris_signals_and_proc_stat() {
        assert_eq!(
            validate_open_uri("https://example.com").unwrap(),
            "https://example.com"
        );
        assert!(validate_open_uri("javascript:alert(1)").is_err());
        assert!(validate_open_uri("https://a.com\nrm -rf").is_err());
        assert!(validate_open_uri("/nonexistent/path/xyz").is_err());

        assert_eq!(parse_signal(None).unwrap().0, "TERM");
        assert_eq!(parse_signal(Some("sigkill")).unwrap().0, "KILL");
        assert!(parse_signal(Some("SEGV")).is_err());

        assert_eq!(
            parse_proc_stat_ppid_state("1234 (my (weird) proc) S 99 1234 0"),
            Some(('S', 99))
        );
        assert!(validate_kill_target(0).is_err());
        assert!(validate_kill_target(1).is_err());
        assert!(validate_kill_target(std::process::id()).is_err());
    }
}

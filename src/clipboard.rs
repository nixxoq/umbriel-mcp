use anyhow::{Context, Result, anyhow};
use rmcp::schemars;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, event_created_child};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(3);
const OWNER_POLL_MS: u64 = 50;
const INLINE_WRITE_LIMIT: usize = 32 * 1024;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardSelection {
    /// Standard clipboard (Ctrl+C / Ctrl+V).
    #[default]
    Clipboard,
    /// Primary selection (highlight / middle-click).
    Primary,
}

impl ClipboardSelection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clipboard => "clipboard",
            Self::Primary => "primary",
        }
    }
}

pub(crate) struct ClipboardOwner {
    stop: Arc<AtomicBool>,
}

impl Drop for ClipboardOwner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
pub(crate) struct ClipboardOwners {
    regular: Option<ClipboardOwner>,
    primary: Option<ClipboardOwner>,
}

impl ClipboardOwners {
    fn set(&mut self, selection: ClipboardSelection, owner: ClipboardOwner) {
        match selection {
            ClipboardSelection::Clipboard => self.regular = Some(owner),
            ClipboardSelection::Primary => self.primary = Some(owner),
        }
    }

    pub(crate) fn clear(&mut self) {
        self.regular = None;
        self.primary = None;
    }
}

#[derive(Default)]
struct ReadState {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    manager_version: u32,
    offers: HashMap<
        ObjectId,
        (
            zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
            Vec<String>,
        ),
    >,
    selection: Option<ObjectId>,
    primary_selection: Option<ObjectId>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ReadState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        if interface == wl_seat::WlSeat::interface().name && state.seat.is_none() {
            state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
        } else if interface
            == zwlr_data_control_manager_v1::ZwlrDataControlManagerV1::interface().name
            && state.manager.is_none()
        {
            let v = version.min(2);
            state.manager_version = v;
            state.manager = Some(
                registry.bind::<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, _, _>(
                    name,
                    v,
                    qh,
                    (),
                ),
            );
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for ReadState {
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

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for ReadState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ReadState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.offers.insert(id.id(), (id, Vec::new()));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.selection = id.map(|o| o.id());
            }
            zwlr_data_control_device_v1::Event::PrimarySelection { id } => {
                state.primary_selection = id.map(|o| o.id());
            }
            _ => {}
        }
    }

    event_created_child!(ReadState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ReadState {
    fn event(
        state: &mut Self,
        proxy: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some((_, mimes)) = state.offers.get_mut(&proxy.id())
            && !mimes.contains(&mime_type)
        {
            mimes.push(mime_type);
        }
    }
}

fn connect_reader(
    selection: ClipboardSelection,
) -> Result<(Connection, EventQueue<ReadState>, ReadState)> {
    let connection = crate::session::current().connect_wayland()?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = ReadState::default();
    queue
        .roundtrip(&mut state)
        .context("could not discover Wayland clipboard globals")?;
    let seat = state
        .seat
        .as_ref()
        .ok_or_else(|| anyhow!("compositor did not advertise wl_seat"))?
        .clone();
    let manager = state
        .manager
        .as_ref()
        .ok_or_else(|| anyhow!("compositor does not offer wlr-data-control-unstable-v1"))?
        .clone();
    if selection == ClipboardSelection::Primary && state.manager_version < 2 {
        return Err(anyhow!(
            "compositor wlr-data-control version {} does not support primary selection (needs v2)",
            state.manager_version
        ));
    }
    let _device = manager.get_data_device(&seat, &qh, ());
    queue
        .roundtrip(&mut state)
        .context("could not read Wayland clipboard offers")?;
    Ok((connection, queue, state))
}

pub fn list_types(selection: ClipboardSelection) -> Result<Vec<String>> {
    let (_conn, _queue, state) = connect_reader(selection)?;
    let selected_id = match selection {
        ClipboardSelection::Clipboard => state.selection,
        ClipboardSelection::Primary => state.primary_selection,
    };
    let Some(id) = selected_id else {
        return Ok(Vec::new());
    };
    Ok(state
        .offers
        .get(&id)
        .map(|(_, mimes)| mimes.clone())
        .unwrap_or_default())
}

pub fn choose_mime_type(available: &[String], requested: Option<&str>) -> Result<String> {
    if available.is_empty() {
        return Err(anyhow!("the clipboard is empty"));
    }
    match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(req) if req.eq_ignore_ascii_case("image") => available
            .iter()
            .find(|m| m.eq_ignore_ascii_case("image/png"))
            .or_else(|| {
                available
                    .iter()
                    .find(|m| m.to_ascii_lowercase().starts_with("image/"))
            })
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "the clipboard holds no image (available types: {})",
                    available.join(", ")
                )
            }),
        Some(req) => available
            .iter()
            .find(|m| m.eq_ignore_ascii_case(req))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "the clipboard does not offer {req:?} (available types: {})",
                    available.join(", ")
                )
            }),
        None => {
            for preferred in [
                "text/plain;charset=utf-8",
                "UTF8_STRING",
                "text/plain",
                "STRING",
            ] {
                if let Some(hit) = available.iter().find(|m| m.eq_ignore_ascii_case(preferred)) {
                    return Ok(hit.clone());
                }
            }
            if let Some(hit) = available
                .iter()
                .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
            {
                return Ok(hit.clone());
            }
            Err(anyhow!(
                "the clipboard holds no text (available types: {})",
                available.join(", ")
            ))
        }
    }
}

pub fn read(
    selection: ClipboardSelection,
    requested_mime: Option<&str>,
) -> Result<(String, Vec<u8>)> {
    let (connection, _queue, state) = connect_reader(selection)?;
    let selected_id = match selection {
        ClipboardSelection::Clipboard => state.selection,
        ClipboardSelection::Primary => state.primary_selection,
    };
    let Some(id) = selected_id else {
        return Err(anyhow!("the {} is empty", selection.as_str()));
    };
    let (offer, mimes) = state
        .offers
        .get(&id)
        .ok_or_else(|| anyhow!("the {} is empty", selection.as_str()))?;
    let chosen = choose_mime_type(mimes, requested_mime)?;

    let (mut rx, tx) = std::io::pipe().context("could not create clipboard receive pipe")?;
    offer.receive(chosen.clone(), tx.as_fd());
    drop(tx);
    connection
        .flush()
        .context("could not send clipboard receive request")?;

    let deadline = Instant::now() + READ_TIMEOUT;
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!(
                "timed out reading {chosen:?} from the {}",
                selection.as_str()
            ));
        }
        let ts = Timespec {
            tv_sec: remaining.as_secs() as i64,
            tv_nsec: remaining.subsec_nanos() as i64,
        };
        let mut fds = [PollFd::new(&rx, PollFlags::IN | PollFlags::HUP)];
        match poll(&mut fds, Some(&ts)) {
            Ok(0) => continue,
            Ok(_) => {
                let n = rx
                    .read(&mut buf)
                    .context("could not read clipboard data from pipe")?;
                if n == 0 {
                    break;
                }
                if bytes.len() + n > MAX_CLIPBOARD_BYTES {
                    return Err(anyhow!(
                        "clipboard payload exceeds maximum size of {} MiB",
                        MAX_CLIPBOARD_BYTES / (1024 * 1024)
                    ));
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(anyhow!("clipboard poll failed: {err}")),
        }
    }
    Ok((chosen, bytes))
}

struct WriteState {
    seat: Option<wl_seat::WlSeat>,
    manager: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    manager_version: u32,
    offers: HashMap<String, Arc<Vec<u8>>>,
    cancelled: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for WriteState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        else {
            return;
        };
        if interface == wl_seat::WlSeat::interface().name && state.seat.is_none() {
            state.seat = Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(7), qh, ()));
        } else if interface
            == zwlr_data_control_manager_v1::ZwlrDataControlManagerV1::interface().name
            && state.manager.is_none()
        {
            let v = version.min(2);
            state.manager_version = v;
            state.manager = Some(
                registry.bind::<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, _, _>(
                    name,
                    v,
                    qh,
                    (),
                ),
            );
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WriteState {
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

impl Dispatch<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1, ()> for WriteState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
        _: zwlr_data_control_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for WriteState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_device_v1::Event::DataOffer { id } = event {
            id.destroy();
        }
    }

    event_created_child!(WriteState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for WriteState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        _: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, ()> for WriteState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some(payload) = state.offers.get(&mime_type).cloned() {
                    let mut file = File::from(fd);
                    if payload.len() <= INLINE_WRITE_LIMIT {
                        let _ = file.write_all(&payload);
                    } else {
                        let _ = std::thread::Builder::new()
                            .name("clipboard-send".to_owned())
                            .spawn(move || {
                                let _ = file.write_all(&payload);
                            });
                    }
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.cancelled = true;
            }
            _ => {}
        }
    }
}

pub fn write_offers(selection: ClipboardSelection, offers: Vec<(String, Vec<u8>)>) -> Result<()> {
    if offers.is_empty() {
        return Err(anyhow!("no clipboard MIME payloads provided"));
    }
    let session = crate::session::current();
    let connection = session.connect_wayland()?;
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut offer_map = HashMap::new();
    let mut mime_order = Vec::with_capacity(offers.len());
    for (mime, data) in offers {
        if data.len() > MAX_CLIPBOARD_BYTES {
            return Err(anyhow!(
                "clipboard payload for {mime:?} exceeds maximum size of {} MiB",
                MAX_CLIPBOARD_BYTES / (1024 * 1024)
            ));
        }
        mime_order.push(mime.clone());
        offer_map.insert(mime, Arc::new(data));
    }
    let mut state = WriteState {
        seat: None,
        manager: None,
        manager_version: 0,
        offers: offer_map,
        cancelled: false,
    };
    queue
        .roundtrip(&mut state)
        .context("could not discover Wayland clipboard globals")?;
    let seat = state
        .seat
        .as_ref()
        .ok_or_else(|| anyhow!("compositor did not advertise wl_seat"))?
        .clone();
    let manager = state
        .manager
        .as_ref()
        .ok_or_else(|| anyhow!("compositor does not offer wlr-data-control-unstable-v1"))?
        .clone();
    if selection == ClipboardSelection::Primary && state.manager_version < 2 {
        return Err(anyhow!(
            "compositor wlr-data-control version {} does not support primary selection (needs v2)",
            state.manager_version
        ));
    }
    let device = manager.get_data_device(&seat, &qh, ());
    let source = manager.create_data_source(&qh, ());
    for mime in &mime_order {
        source.offer(mime.clone());
    }
    match selection {
        ClipboardSelection::Clipboard => device.set_selection(Some(&source)),
        ClipboardSelection::Primary => device.set_primary_selection(Some(&source)),
    }
    queue
        .roundtrip(&mut state)
        .context("could not set Wayland clipboard selection")?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let thread_name = format!("clipboard-{}", selection.as_str());
    std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let _keep_alive = (connection, device, source);
            while !state.cancelled && !stop_flag.load(Ordering::Relaxed) {
                let _ = queue.dispatch_pending(&mut state);
                let _ = queue.flush();
                if let Some(guard) = queue.prepare_read() {
                    let fd = guard.connection_fd();
                    let ts = Timespec {
                        tv_sec: 0,
                        tv_nsec: (OWNER_POLL_MS * 1_000_000) as i64,
                    };
                    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
                    match poll(&mut fds, Some(&ts)) {
                        Ok(n) if n > 0 => {
                            if guard.read().is_err() {
                                break;
                            }
                        }
                        Ok(_) => drop(guard),
                        Err(rustix::io::Errno::INTR) => drop(guard),
                        Err(_) => break,
                    }
                }
            }
        })
        .context("could not start clipboard selection thread")?;

    session
        .clipboard_owners
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .set(selection, ClipboardOwner { stop });
    Ok(())
}

pub fn text_offers(text: &str, custom_mime: Option<&str>) -> Vec<(String, Vec<u8>)> {
    let bytes = text.as_bytes().to_vec();
    match custom_mime.map(str::trim).filter(|m| !m.is_empty()) {
        Some(mime) => vec![(mime.to_owned(), bytes)],
        None => vec![
            ("text/plain;charset=utf-8".to_owned(), bytes.clone()),
            ("text/plain".to_owned(), bytes.clone()),
            ("UTF8_STRING".to_owned(), bytes),
        ],
    }
}

pub fn format_uri_list(items: &[String]) -> Result<String> {
    if items.is_empty() {
        return Err(anyhow!(
            "file_uris must contain at least one path or file:// URI"
        ));
    }
    let mut lines = Vec::with_capacity(items.len());
    for raw in items {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("file_uris contains an empty entry"));
        }
        if trimmed.starts_with("file://") {
            lines.push(trimmed.to_owned());
        } else {
            let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
                let home = std::env::var("HOME")
                    .context("HOME is not set, cannot expand ~/ in file_uris")?;
                format!("{home}/{rest}")
            } else {
                trimmed.to_owned()
            };
            if !Path::new(&expanded).is_absolute() {
                return Err(anyhow!(
                    "file_uris entry {trimmed:?} must be an absolute path, ~/..., or file:// URI"
                ));
            }
            lines.push(format!("file://{}", percent_encode_path(&expanded)));
        }
    }
    Ok(format!("{}\r\n", lines.join("\r\n")))
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

pub fn parse_uri_list(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chooses_expected_mime_types() {
        let mimes: Vec<String> = vec![
            "image/png".into(),
            "text/plain".into(),
            "text/plain;charset=utf-8".into(),
        ];
        assert_eq!(
            choose_mime_type(&mimes, None).unwrap(),
            "text/plain;charset=utf-8"
        );
        assert_eq!(
            choose_mime_type(&mimes, Some("image")).unwrap(),
            "image/png"
        );
        assert_eq!(
            choose_mime_type(&mimes, Some("IMAGE/PNG")).unwrap(),
            "image/png"
        );
        assert!(choose_mime_type(&mimes, Some("text/html")).is_err());
        assert!(choose_mime_type(&[], None).is_err());
    }

    #[test]
    fn formats_and_parses_rfc2483_uri_lists() {
        let formatted = format_uri_list(&[
            "/tmp/hello world.png".into(),
            "file:///tmp/already.txt".into(),
        ])
        .unwrap();
        assert_eq!(
            formatted,
            "file:///tmp/hello%20world.png\r\nfile:///tmp/already.txt\r\n"
        );
        assert_eq!(
            parse_uri_list(&format!("# comment\r\n{formatted}")),
            vec!["file:///tmp/hello%20world.png", "file:///tmp/already.txt"]
        );
        assert!(format_uri_list(&[]).is_err());
        assert!(format_uri_list(&["relative/file.txt".into()]).is_err());
    }
}

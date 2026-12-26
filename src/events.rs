use anyhow::{Context, Result, anyhow};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

pub const ALLOWED_EVENT_FAMILIES: &[&str] = &[
    "theme",
    "overview",
    "keyboard_layout",
    "windows",
    "workspaces",
    "submap",
    "screencast",
    "layers",
    "outputs",
];

const STREAM_POLL_SLICE: Duration = Duration::from_millis(50);

pub fn validate_event_families(events: &[String]) -> Result<Vec<String>> {
    if events.is_empty() {
        return Err(anyhow!(
            "events must list at least one Umbriel event family ({})",
            ALLOWED_EVENT_FAMILIES.join(", ")
        ));
    }
    let mut normalized = Vec::with_capacity(events.len());
    let mut seen = HashSet::new();
    for raw in events {
        let name = raw.trim().to_ascii_lowercase();
        if !ALLOWED_EVENT_FAMILIES.contains(&name.as_str()) {
            return Err(anyhow!(
                "unknown Umbriel event family {raw:?}; expected one of: {}",
                ALLOWED_EVENT_FAMILIES.join(", ")
            ));
        }
        if seen.insert(name.clone()) {
            normalized.push(name);
        }
    }
    Ok(normalized)
}

pub struct EventStream {
    reader: BufReader<UnixStream>,
}

impl EventStream {
    pub fn connect(events: &[&str]) -> Result<Self> {
        let path = crate::ipc::socket_path()?;
        let stream = UnixStream::connect(&path).with_context(|| {
            format!("cannot reach umbriel at {path}; is the compositor running?")
        })?;
        stream.set_read_timeout(Some(STREAM_POLL_SLICE))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        let mut outgoing = stream.try_clone()?;
        writeln!(
            outgoing,
            "{}",
            json!({ "cmd": "subscribe", "events": events })
        )?;
        outgoing.flush()?;
        Ok(Self {
            reader: BufReader::new(stream),
        })
    }

    pub fn next_until(
        &mut self,
        deadline: Instant,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<Option<(String, Value)>> {
        let mut line = String::new();
        loop {
            if is_cancelled() {
                return Err(anyhow!("wait was cancelled"));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => return Err(anyhow!("Umbriel event stream closed")),
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let msg: Value = serde_json::from_str(trimmed)
                        .with_context(|| format!("unparseable Umbriel event: {trimmed}"))?;
                    if let Some(err) = msg.get("err") {
                        return Err(anyhow!("umbriel rejected subscribe: {err}"));
                    }
                    if let Some(event) = msg.get("event").and_then(Value::as_str) {
                        let data = msg.get("data").cloned().unwrap_or(Value::Null);
                        return Ok(Some((event.to_owned(), data)));
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WindowWaitCondition {
    /// Wait until a matching window exists (default).
    #[default]
    Appear,
    /// Wait until no matching window exists.
    Disappear,
    /// Wait until a matching window holds keyboard focus.
    Focus,
    /// Wait until a matching window's title changes (and optionally contains `title_contains`).
    TitleChange,
}

impl WindowWaitCondition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Appear => "appear",
            Self::Disappear => "disappear",
            Self::Focus => "focus",
            Self::TitleChange => "title_change",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct WindowMatcher {
    pub window_id: Option<String>,
    pub app_id: Option<String>,
    pub title_contains: Option<String>,
    pub workspace: Option<String>,
    pub output: Option<String>,
}

impl WindowMatcher {
    pub fn is_empty(&self) -> bool {
        self.window_id.is_none()
            && self.app_id.is_none()
            && self.title_contains.is_none()
            && self.workspace.is_none()
            && self.output.is_none()
    }

    fn matches_with_title(&self, window: &Value, check_title: bool) -> bool {
        let str_field = |key: &str| window.get(key).and_then(Value::as_str).unwrap_or("");
        if let Some(id) = &self.window_id
            && str_field("id") != id.trim()
        {
            return false;
        }
        if let Some(app) = &self.app_id
            && !str_field("app_id").eq_ignore_ascii_case(app.trim())
        {
            return false;
        }
        if check_title
            && let Some(needle) = &self.title_contains
            && !str_field("title")
                .to_lowercase()
                .contains(&needle.trim().to_lowercase())
        {
            return false;
        }
        if let Some(ws) = &self.workspace {
            let actual = str_field("workspace");
            let wanted = ws.trim();
            let ws_match = actual == wanted
                || actual
                    .rsplit_once(':')
                    .is_some_and(|(_, suffix)| suffix == wanted);
            if !ws_match {
                return false;
            }
        }
        if let Some(out) = &self.output
            && str_field("output") != out.trim()
        {
            return false;
        }
        true
    }
}

fn is_window_focused(window: &Value, has_active_field: bool) -> bool {
    if has_active_field {
        window.get("active").and_then(Value::as_bool) == Some(true)
    } else {
        window.get("focused").and_then(Value::as_bool) == Some(true)
    }
}

struct WindowWaitState {
    condition: WindowWaitCondition,
    matcher: WindowMatcher,
    ignore_existing: bool,
    initial_ids: Option<HashSet<String>>,
    initial_titles: Option<HashMap<String, String>>,
}

impl WindowWaitState {
    fn new(condition: WindowWaitCondition, matcher: WindowMatcher, ignore_existing: bool) -> Self {
        Self {
            condition,
            matcher,
            ignore_existing,
            initial_ids: None,
            initial_titles: None,
        }
    }

    fn evaluate(&mut self, windows: &[Value]) -> Option<Option<Value>> {
        let has_active = windows.iter().any(|w| w.get("active").is_some());
        match self.condition {
            WindowWaitCondition::Appear => {
                if self.ignore_existing && self.initial_ids.is_none() {
                    let ids = windows
                        .iter()
                        .filter(|w| self.matcher.matches_with_title(w, true))
                        .filter_map(|w| w.get("id").and_then(Value::as_str).map(str::to_owned))
                        .collect();
                    self.initial_ids = Some(ids);
                    return None;
                }
                let found = windows.iter().find(|w| {
                    self.matcher.matches_with_title(w, true)
                        && self.initial_ids.as_ref().is_none_or(|seen| {
                            w.get("id")
                                .and_then(Value::as_str)
                                .is_none_or(|id| !seen.contains(id))
                        })
                });
                found.cloned().map(Some)
            }
            WindowWaitCondition::Disappear => {
                let any_present = windows
                    .iter()
                    .any(|w| self.matcher.matches_with_title(w, true));
                (!any_present).then_some(None)
            }
            WindowWaitCondition::Focus => windows
                .iter()
                .find(|w| {
                    self.matcher.matches_with_title(w, true) && is_window_focused(w, has_active)
                })
                .cloned()
                .map(Some),
            WindowWaitCondition::TitleChange => {
                if self.initial_titles.is_none() {
                    let titles = windows
                        .iter()
                        .filter(|w| self.matcher.matches_with_title(w, false))
                        .filter_map(|w| {
                            let id = w.get("id").and_then(Value::as_str)?.to_owned();
                            let title = w
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            Some((id, title))
                        })
                        .collect();
                    self.initial_titles = Some(titles);
                    return None;
                }
                let baseline = self.initial_titles.as_ref().unwrap();
                windows
                    .iter()
                    .find(|w| {
                        if !self.matcher.matches_with_title(w, true) {
                            return false;
                        }
                        let Some(id) = w.get("id").and_then(Value::as_str) else {
                            return false;
                        };
                        let title = w.get("title").and_then(Value::as_str).unwrap_or("");
                        baseline.get(id).is_some_and(|old| old != title)
                    })
                    .cloned()
                    .map(Some)
            }
        }
    }
}

pub fn wait_for_window(
    condition: WindowWaitCondition,
    matcher: WindowMatcher,
    ignore_existing: bool,
    timeout: Duration,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Value> {
    if condition == WindowWaitCondition::Disappear && matcher.is_empty() {
        return Err(anyhow!(
            "wait_for_window(condition=\"disappear\") requires at least one filter (window_id, \
             app_id, title_contains, workspace, or output)"
        ));
    }
    let started = Instant::now();
    let deadline = started + timeout;
    let mut stream = EventStream::connect(&["windows"])?;
    let mut state = WindowWaitState::new(condition, matcher, ignore_existing);
    let mut last_count = 0usize;

    while let Some((event, data)) = stream.next_until(deadline, is_cancelled)? {
        if event != "windows" {
            continue;
        }
        let windows = data.as_array().map(Vec::as_slice).unwrap_or(&[]);
        last_count = windows.len();
        if let Some(matched_window) = state.evaluate(windows) {
            return Ok(json!({
                "matched": true,
                "condition": condition.as_str(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "window": matched_window,
                "windows_count": last_count,
            }));
        }
    }

    Ok(json!({
        "matched": false,
        "condition": condition.as_str(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "windows_count": last_count,
    }))
}

pub fn wait_for_event(
    events: &[String],
    ignore_initial: bool,
    contains_text: Option<&str>,
    timeout: Duration,
    is_cancelled: &impl Fn() -> bool,
) -> Result<Value> {
    let families = validate_event_families(events)?;
    let family_refs: Vec<&str> = families.iter().map(String::as_str).collect();
    let needle = contains_text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);

    let started = Instant::now();
    let deadline = started + timeout;
    let mut stream = EventStream::connect(&family_refs)?;
    let mut initial_seen: HashMap<String, Value> = HashMap::new();

    while let Some((event, data)) = stream.next_until(deadline, is_cancelled)? {
        if !families.contains(&event) {
            continue;
        }
        if ignore_initial && !initial_seen.contains_key(&event) {
            initial_seen.insert(event, data);
            continue;
        }
        if ignore_initial && initial_seen.get(&event) == Some(&data) {
            continue;
        }
        if let Some(ref sub) = needle
            && !data.to_string().to_lowercase().contains(sub)
        {
            initial_seen.insert(event, data);
            continue;
        }
        return Ok(json!({
            "matched": true,
            "event": event,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "data": data,
        }));
    }

    Ok(json!({
        "matched": false,
        "events": families,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_event_families_and_deduplicates() {
        assert_eq!(
            validate_event_families(&["Windows".into(), "workspaces".into(), "windows".into()])
                .unwrap(),
            vec!["windows", "workspaces"]
        );
        assert!(validate_event_families(&[]).is_err());
        assert!(validate_event_families(&["bogus".into()]).is_err());
    }

    #[test]
    fn window_wait_state_handles_appear_disappear_focus_and_title_change() {
        let w1 = json!({"id": "w1", "app_id": "kitty", "title": "Init", "workspace": "DP-1:1", "active": false});
        let w1_focused = json!({"id": "w1", "app_id": "kitty", "title": "Init", "workspace": "DP-1:1", "active": true});
        let w1_renamed = json!({"id": "w1", "app_id": "kitty", "title": "Ready", "workspace": "DP-1:1", "active": true});
        let w2 = json!({"id": "w2", "app_id": "kitty", "title": "New", "workspace": "DP-1:2", "active": true});

        let matcher = WindowMatcher {
            app_id: Some("kitty".into()),
            ..Default::default()
        };

        // appear with ignore_existing skips w1 and matches w2
        let mut appear = WindowWaitState::new(WindowWaitCondition::Appear, matcher.clone(), true);
        assert!(appear.evaluate(std::slice::from_ref(&w1)).is_none());
        let hit = appear.evaluate(&[w1.clone(), w2.clone()]).unwrap().unwrap();
        assert_eq!(hit["id"], "w2");

        // disappear waits until no matching window remains
        let mut disappear =
            WindowWaitState::new(WindowWaitCondition::Disappear, matcher.clone(), false);
        assert!(disappear.evaluate(std::slice::from_ref(&w1)).is_none());
        assert_eq!(disappear.evaluate(&[]), Some(None));

        // focus waits for active=true
        let mut focus = WindowWaitState::new(WindowWaitCondition::Focus, matcher.clone(), false);
        assert!(focus.evaluate(std::slice::from_ref(&w1)).is_none());
        assert_eq!(
            focus
                .evaluate(std::slice::from_ref(&w1_focused))
                .unwrap()
                .unwrap()["id"],
            "w1"
        );

        // title_change records baseline and matches changed title matching filter
        let mut title = WindowWaitState::new(
            WindowWaitCondition::TitleChange,
            WindowMatcher {
                window_id: Some("w1".into()),
                title_contains: Some("ready".into()),
                ..Default::default()
            },
            false,
        );
        assert!(title.evaluate(std::slice::from_ref(&w1)).is_none());
        assert!(title.evaluate(std::slice::from_ref(&w1_focused)).is_none());
        assert_eq!(
            title
                .evaluate(std::slice::from_ref(&w1_renamed))
                .unwrap()
                .unwrap()["title"],
            "Ready"
        );
    }
}

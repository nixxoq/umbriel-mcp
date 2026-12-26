use crate::screen::{self, Area, Capture, Fingerprint, TextMatch};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

pub const DEFAULT_WAIT: Duration = Duration::from_secs(10);
pub const LONGEST_WAIT: Duration = Duration::from_secs(30);
pub const DEFAULT_SETTLE: Duration = Duration::from_millis(500);
pub const LONGEST_SETTLE: Duration = Duration::from_secs(5);
const CHANGE_POLL: Duration = Duration::from_millis(150);
const TEXT_POLL: Duration = Duration::from_millis(250);

struct LastSight {
    fingerprint: Fingerprint,
    captured_at: SystemTime,
    native_png: Vec<u8>,
}

#[derive(Default)]
pub struct Watcher {
    last_sights: Mutex<HashMap<String, LastSight>>,
    window_titles: Mutex<HashMap<String, String>>,
}

pub fn bounded(requested_ms: Option<u64>, default: Duration, longest: Duration) -> Duration {
    requested_ms
        .map(Duration::from_millis)
        .unwrap_or(default)
        .min(longest)
}

fn title_change_note(window_id: &str, previous: Option<&str>, now: &str) -> Option<String> {
    let previous = previous?;
    (previous != now).then(|| {
        format!(
            "Window {window_id}'s title is now {now:?}; it was {previous:?} at the previous \
             capture, so it may be showing a different page or the user may be using it."
        )
    })
}

impl Watcher {
    pub fn capture(&self, area: &Area, max_width: u32) -> Result<(Capture, Vec<String>)> {
        self.capture_until(area, max_width, None)
    }

    pub fn capture_until(
        &self,
        area: &Area,
        max_width: u32,
        deadline: Option<Instant>,
    ) -> Result<(Capture, Vec<String>)> {
        let shot = screen::capture_until(area, max_width, deadline)?;
        let notes = self.remember(area, &shot);
        Ok((shot, notes))
    }

    fn remember(&self, area: &Area, shot: &Capture) -> Vec<String> {
        let mut sights = self.last_sights.lock().expect("last sights lock");
        if sights.len() >= 8
            && !sights.contains_key(&area.key())
            && let Some(oldest_key) = sights
                .iter()
                .min_by_key(|(_, v)| v.captured_at)
                .map(|(k, _)| k.clone())
        {
            sights.remove(&oldest_key);
        }
        sights.insert(
            area.key(),
            LastSight {
                fingerprint: shot.fingerprint.clone(),
                captured_at: shot.captured_at,
                native_png: shot.native_png.clone(),
            },
        );
        drop(sights);
        let (Area::Window(id), Some(title)) = (area, &shot.window_title) else {
            return Vec::new();
        };
        let previous = self
            .window_titles
            .lock()
            .expect("window titles lock")
            .insert(id.clone(), title.clone());
        title_change_note(id, previous.as_deref(), title)
            .into_iter()
            .collect()
    }

    fn last_sight(&self, area: &Area) -> Option<(Fingerprint, SystemTime)> {
        self.last_sights
            .lock()
            .expect("last sights lock")
            .get(&area.key())
            .map(|sight| (sight.fingerprint.clone(), sight.captured_at))
    }

    pub fn last_png(&self, area: &Area) -> Option<Vec<u8>> {
        self.last_sights
            .lock()
            .expect("last sights lock")
            .get(&area.key())
            .map(|sight| sight.native_png.clone())
    }

    pub fn wait_for_text_with(
        &self,
        area: &Area,
        target: &str,
        timeout: Duration,
        max_width: u32,
        exact: bool,
        is_cancelled: &(impl Fn() -> bool + Sync),
    ) -> Result<TextWait> {
        let started = Instant::now();
        let mut attempts = 0;
        let mut last_png: Option<Vec<u8>> = None;
        loop {
            if is_cancelled() {
                return Err(anyhow::anyhow!("wait_for_text was cancelled"));
            }
            let (shot, notes) = self.capture(area, max_width)?;
            attempts += 1;
            let unchanged = last_png
                .as_deref()
                .is_some_and(|prev| prev == shot.native_png.as_slice());
            if !unchanged {
                let matches = shot.find_text_cancellable(target, exact, is_cancelled)?;
                if !matches.is_empty() {
                    return Ok(TextWait::Found {
                        matches,
                        shot: Box::new(shot),
                        notes,
                        after: started.elapsed(),
                    });
                }
                last_png = Some(shot.native_png);
            }
            if started.elapsed() >= timeout {
                return Ok(TextWait::NotFound { attempts });
            }
            std::thread::sleep(TEXT_POLL);
        }
    }

    pub fn wait_for_change_with(
        &self,
        area: &Area,
        timeout: Duration,
        settle: Duration,
        max_width: u32,
        is_cancelled: &impl Fn() -> bool,
    ) -> Result<ChangeWait> {
        let started = Instant::now();
        let (baseline, baseline_time, compared_with_earlier_capture) = match self.last_sight(area) {
            Some((fingerprint, time)) => (fingerprint, time, true),
            None => {
                let (shot, _) = self.capture(area, max_width)?;
                (shot.fingerprint, shot.captured_at, false)
            }
        };
        let mut latest = loop {
            if is_cancelled() {
                return Err(anyhow::anyhow!("wait_for_change was cancelled"));
            }
            let (shot, notes) = self.capture(area, max_width)?;
            if shot.fingerprint.differs_from(&baseline) {
                break (shot, notes);
            }
            if started.elapsed() >= timeout {
                return Ok(ChangeWait::Unchanged {
                    since: baseline_time,
                    compared_with_earlier_capture,
                });
            }
            std::thread::sleep(CHANGE_POLL);
        };
        let changed_after = started.elapsed();
        let mut steady_since = Instant::now();
        loop {
            if is_cancelled() {
                return Err(anyhow::anyhow!("wait_for_change was cancelled"));
            }
            if steady_since.elapsed() >= settle {
                return Ok(ChangeWait::Settled {
                    shot: Box::new(latest.0),
                    notes: latest.1,
                    changed_after,
                    settled_after: started.elapsed(),
                });
            }
            if started.elapsed() >= timeout {
                return Ok(ChangeWait::StillChanging {
                    shot: Box::new(latest.0),
                    notes: latest.1,
                    changed_after,
                });
            }
            std::thread::sleep(CHANGE_POLL);
            let next = self.capture(area, max_width)?;
            if next.0.fingerprint.differs_from(&latest.0.fingerprint) {
                steady_since = Instant::now();
            }
            latest = next;
        }
    }
}

pub enum TextWait {
    Found {
        matches: Vec<TextMatch>,
        shot: Box<Capture>,
        notes: Vec<String>,
        after: Duration,
    },
    NotFound {
        attempts: u32,
    },
}

pub enum ChangeWait {
    Settled {
        shot: Box<Capture>,
        notes: Vec<String>,
        changed_after: Duration,
        settled_after: Duration,
    },
    StillChanging {
        shot: Box<Capture>,
        notes: Vec<String>,
        changed_after: Duration,
    },
    Unchanged {
        since: SystemTime,
        compared_with_earlier_capture: bool,
    },
}

pub fn seconds(duration: Duration) -> String {
    format!("{:.1} s", duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::{bounded, title_change_note};
    use std::time::Duration;

    #[test]
    fn waits_default_and_are_capped() {
        let default = Duration::from_secs(10);
        let longest = Duration::from_secs(30);
        assert_eq!(bounded(None, default, longest), default);
        assert_eq!(
            bounded(Some(700), default, longest),
            Duration::from_millis(700)
        );
        assert_eq!(bounded(Some(600_000), default, longest), longest);
    }

    #[test]
    fn only_a_changed_title_is_noted() {
        assert!(title_change_note("w", None, "HRMS").is_none());
        assert!(title_change_note("w", Some("HRMS"), "HRMS").is_none());
        let note = title_change_note("w", Some("HRMS"), "WhatsApp").unwrap();
        assert!(
            note.contains("\"WhatsApp\"") && note.contains("was \"HRMS\""),
            "{note}"
        );
    }
}

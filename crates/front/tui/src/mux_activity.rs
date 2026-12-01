//! Activity feed for the sidebar: sessions that are working, waiting on input, or recently
//! finished a turn, plus the bell policy for finished turns.

use hrn_edge_ipc::{AgentDriverKind, NotifySound, TabDto, TabStatus};
use std::collections::HashMap;

/// Finished turns stay listed this long after the daemon confirmed them.
const RECENT_DONE_MS: u64 = 30 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ActivityKind {
    /// Agent stopped on a question or permission prompt.
    Waiting,
    /// Turn finished and the tab has not been on screen since.
    Unseen,
    Working,
    /// Turn finished and already looked at.
    Done,
}

#[derive(Debug)]
pub(crate) struct ActivityRow<'a> {
    pub(crate) tab: &'a TabDto,
    pub(crate) kind: ActivityKind,
    /// When the row's state began (Unix ms): turn end, prompt, or first sight of work.
    pub(crate) since_ms: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ActivityTracker {
    /// Last `turn_done_at_ms` per tab that was on screen after it landed.
    seen_done: HashMap<String, u64>,
    known_done: HashMap<String, u64>,
    known_status: HashMap<String, TabStatus>,
    working_since: HashMap<String, u64>,
    bell: bool,
}

impl ActivityTracker {
    /// Adopt a full tab snapshot without ringing; whatever already finished counts as seen.
    pub(crate) fn baseline(&mut self, tabs: &[TabDto], now_ms: u64) {
        self.known_done.clear();
        self.known_status.clear();
        self.working_since
            .retain(|id, _| tabs.iter().any(|t| t.id == *id));
        for tab in tabs {
            if let Some(done) = tab.turn_done_at_ms {
                self.known_done.insert(tab.id.clone(), done);
                self.seen_done.entry(tab.id.clone()).or_insert(done);
            }
            if tab.status == TabStatus::Working {
                self.working_since.entry(tab.id.clone()).or_insert(now_ms);
            }
            self.known_status.insert(tab.id.clone(), tab.status);
        }
    }

    /// Record one tab update; rings when a turn just finished or the agent started waiting.
    pub(crate) fn observe(
        &mut self,
        tab: &TabDto,
        on_screen: bool,
        sound: NotifySound,
        now_ms: u64,
    ) {
        let prev_done = self.known_done.get(&tab.id).copied();
        let new_done = tab
            .turn_done_at_ms
            .filter(|done| prev_done.is_none_or(|p| *done > p));
        let prev_status = self.known_status.insert(tab.id.clone(), tab.status);
        let started_waiting =
            tab.status == TabStatus::WaitingInput && prev_status != Some(TabStatus::WaitingInput);
        if tab.status == TabStatus::Working {
            self.working_since.entry(tab.id.clone()).or_insert(now_ms);
        } else {
            self.working_since.remove(&tab.id);
        }
        if let Some(done) = new_done {
            self.known_done.insert(tab.id.clone(), done);
            if on_screen {
                self.seen_done.insert(tab.id.clone(), done);
            }
        }
        let rings = match sound {
            NotifySound::Off => false,
            NotifySound::Background => !on_screen,
            NotifySound::All => true,
        };
        if rings && tab.driver != AgentDriverKind::Shell && (new_done.is_some() || started_waiting)
        {
            self.bell = true;
        }
    }

    /// The tab is on screen: its finished turn is no longer news.
    pub(crate) fn mark_seen(&mut self, tab_id: &str, turn_done_at_ms: Option<u64>) {
        if let Some(done) = turn_done_at_ms
            && self.seen_done.get(tab_id) != Some(&done)
        {
            self.seen_done.insert(tab_id.to_owned(), done);
        }
    }

    pub(crate) fn forget(&mut self, tab_id: &str) {
        self.seen_done.remove(tab_id);
        self.known_done.remove(tab_id);
        self.known_status.remove(tab_id);
        self.working_since.remove(tab_id);
    }

    /// Whether a bell is owed; clears it.
    pub(crate) const fn take_bell(&mut self) -> bool {
        std::mem::replace(&mut self.bell, false)
    }

    /// Rows for the sidebar panel: waiting first, then unseen results, running turns, and
    /// recently finished ones; newest first inside each group.
    pub(crate) fn rows<'a>(&self, tabs: &'a [TabDto], now_ms: u64) -> Vec<ActivityRow<'a>> {
        let mut rows: Vec<ActivityRow<'a>> = tabs
            .iter()
            .filter(|t| t.driver != AgentDriverKind::Shell)
            .filter_map(|tab| {
                let (kind, since_ms) = match tab.status {
                    TabStatus::WaitingInput => (ActivityKind::Waiting, tab.updated_at_ms),
                    TabStatus::Working => (
                        ActivityKind::Working,
                        self.working_since
                            .get(&tab.id)
                            .copied()
                            .unwrap_or(tab.updated_at_ms),
                    ),
                    TabStatus::Idle => {
                        let done = tab.turn_done_at_ms?;
                        if now_ms.saturating_sub(done) > RECENT_DONE_MS {
                            return None;
                        }
                        let seen = self.seen_done.get(&tab.id).is_some_and(|s| *s >= done);
                        let kind = if seen {
                            ActivityKind::Done
                        } else {
                            ActivityKind::Unseen
                        };
                        (kind, done)
                    }
                    TabStatus::Starting | TabStatus::Exited | TabStatus::Error => return None,
                };
                Some(ActivityRow {
                    tab,
                    kind,
                    since_ms,
                })
            })
            .collect();
        rows.sort_by(|a, b| a.kind.cmp(&b.kind).then(b.since_ms.cmp(&a.since_ms)));
        rows
    }

    /// Any running turn, so the spinner keeps animating.
    pub(crate) fn any_working(tabs: &[TabDto]) -> bool {
        tabs.iter()
            .any(|t| t.status == TabStatus::Working && t.driver != AgentDriverKind::Shell)
    }
}

/// Compact age for a row: `5s`, `3m`, `2h`.
pub(crate) fn short_age(since_ms: u64, now_ms: u64) -> String {
    let secs = now_ms.saturating_sub(since_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrn_edge_ipc::TabRole;

    fn tab(id: &str, status: TabStatus, done: Option<u64>) -> TabDto {
        let raw = serde_json::json!({
            "id": id, "index": 1, "title": id, "driver": "agy", "cwd": "/w", "pane_id": "p",
            "is_conductor": false, "role": TabRole::Session, "status": status, "cols": 80,
            "rows": 24, "created_at_ms": 1, "updated_at_ms": 10, "turn_done_at_ms": done,
            "last_message": null, "model": null, "cli_session_id": null, "transcript_path": null,
            "chat_history": [], "workspace_id": "ws_1"
        });
        serde_json::from_value(raw).unwrap()
    }

    #[test]
    fn finished_turn_rings_in_background_and_stays_unseen_until_viewed() {
        let mut t = ActivityTracker::default();
        t.baseline(&[tab("a", TabStatus::Working, None)], 0);
        assert!(!t.take_bell());

        let done = tab("a", TabStatus::Idle, Some(5_000));
        t.observe(&done, false, NotifySound::Background, 5_000);
        assert!(t.take_bell());
        assert!(!t.take_bell());
        let tabs = [done.clone()];
        assert_eq!(
            t.rows(&tabs, 6_000).first().map(|r| r.kind),
            Some(ActivityKind::Unseen)
        );

        t.mark_seen(&done.id, done.turn_done_at_ms);
        assert_eq!(
            t.rows(&tabs, 6_000).first().map(|r| r.kind),
            Some(ActivityKind::Done)
        );
        assert!(t.rows(&tabs, 5_000 + RECENT_DONE_MS + 1).is_empty());
    }

    #[test]
    fn bell_policy_follows_notify_sound_and_ignores_repeats() {
        let mut t = ActivityTracker::default();
        let done = tab("a", TabStatus::Idle, Some(7));
        t.observe(&done, true, NotifySound::Background, 7);
        assert!(
            !t.take_bell(),
            "on-screen tab stays quiet in background mode"
        );
        t.observe(
            &tab("a", TabStatus::Idle, Some(9)),
            true,
            NotifySound::All,
            9,
        );
        assert!(t.take_bell());
        t.observe(
            &tab("a", TabStatus::Idle, Some(9)),
            false,
            NotifySound::All,
            9,
        );
        assert!(!t.take_bell(), "same turn twice rings once");
        t.observe(
            &tab("b", TabStatus::Idle, Some(9)),
            false,
            NotifySound::Off,
            9,
        );
        assert!(!t.take_bell());
        t.observe(
            &tab("c", TabStatus::WaitingInput, None),
            false,
            NotifySound::Background,
            9,
        );
        assert!(t.take_bell());
    }

    #[test]
    fn rows_put_waiting_and_unseen_ahead_of_running_work() {
        let mut t = ActivityTracker::default();
        let tabs = [
            tab("run", TabStatus::Working, None),
            tab("ask", TabStatus::WaitingInput, None),
            tab("new", TabStatus::Idle, Some(50)),
            tab("old", TabStatus::Idle, Some(40)),
            tab("quiet", TabStatus::Idle, None),
        ];
        t.baseline(&tabs[..1], 0);
        t.mark_seen(&tabs[3].id, tabs[3].turn_done_at_ms);
        let ids: Vec<&str> = t
            .rows(&tabs, 100)
            .iter()
            .map(|r| r.tab.id.as_str())
            .collect();
        assert_eq!(ids, ["ask", "new", "run", "old"]);
    }
}

//! Pure state machine, navigation tree, modal forms, and backend dispatch for fullscreen `hrn-mux`.

use crate::mux::{MuxExitAction, MuxUiBackend, MuxUiUpdate};
use crate::mux_keys::{
    AttachedShortcut, classify_attached_shortcut, encode_bracketed_paste, encode_key_for_pty,
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use hrn_edge_ipc::{
    AgentDriverKind, CreateTabRequest, MuxEvent, SubResultDto, SubagentPaneDto, TabDto, TabStatus,
};
use std::collections::HashSet;
use std::path::PathBuf;

pub(crate) const SIDEBAR_WIDTH: u16 = 30;
const MIN_WIDTH_FOR_SIDEBAR: u16 = 72;
const DEFAULT_SCROLLBACK: usize = 1000;

/// Active input mode of the `hrn-mux` TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MuxMode {
    /// Sidebar & multiplexer shortcut navigation (`j/k/0-9/n/p/x/b/Enter/q/Q`).
    Nav,
    /// Raw keyboard passthrough directly to the active PTY pane (`Ctrl+]` returns to `Nav`).
    Attached,
}

/// One selectable entry in the left sidebar tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NavEntry {
    /// Top-level agent tab (`#0` Conductor or `#1..N` project tab).
    Tab { tab_id: String },
    /// Nested flat (`depth = 1`) leaf subagent under `tab_id`.
    Subagent { tab_id: String, sub_id: String },
}

/// Interactive overlay modal displayed on top of the main viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MuxModal {
    /// Create a new tab (`n`).
    NewTab(NewTabForm),
    /// Send a prompt via the driver's verified submit path (`p`).
    Prompt { tab_id: String, text: String },
    /// Confirm stopping the entire detached daemon (`Q`).
    ConfirmStopDaemon,
}

/// Editable fields inside the New Tab modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewTabForm {
    pub(crate) driver_idx: usize,
    pub(crate) field: usize,
    pub(crate) cwd: String,
    pub(crate) title: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
}

impl NewTabForm {
    pub(crate) const DRIVERS: [AgentDriverKind; 4] = [
        AgentDriverKind::Claude,
        AgentDriverKind::Codex,
        AgentDriverKind::Agy,
        AgentDriverKind::Hrn,
    ];

    fn new(default_cwd: &str) -> Self {
        Self {
            driver_idx: 0,
            field: 0,
            cwd: default_cwd.to_owned(),
            title: String::new(),
            model: String::new(),
            prompt: String::new(),
        }
    }

    pub(crate) fn driver(&self) -> AgentDriverKind {
        Self::DRIVERS
            .get(self.driver_idx)
            .copied()
            .unwrap_or(AgentDriverKind::Claude)
    }

    fn active_input_mut(&mut self) -> Option<&mut String> {
        match self.field {
            1 => Some(&mut self.cwd),
            2 => Some(&mut self.title),
            3 => Some(&mut self.model),
            4 => Some(&mut self.prompt),
            _ => None,
        }
    }
}

/// Complete client-side state for the fullscreen `hrn-mux` TUI.
pub(crate) struct MuxAppState {
    pub(crate) default_cwd: PathBuf,
    pub(crate) tabs: Vec<TabDto>,
    pub(crate) expanded_tabs: HashSet<String>,
    pub(crate) nav_items: Vec<NavEntry>,
    pub(crate) selected: usize,
    pub(crate) mode: MuxMode,
    pub(crate) sidebar_open: bool,
    pub(crate) modal: Option<MuxModal>,
    pub(crate) active_pane_id: Option<String>,
    pub(crate) parser: vt100::Parser,
    pub(crate) pane_cols: u16,
    pub(crate) pane_rows: u16,
    pub(crate) inspected_sub_result: Option<SubResultDto>,
    pub(crate) artifact_scroll: u16,
    pub(crate) status_notice: Option<String>,
    pub(crate) exit_action: Option<MuxExitAction>,
}

impl MuxAppState {
    pub(crate) fn new(default_cwd: PathBuf, term_cols: u16, term_rows: u16) -> Self {
        let (pane_cols, pane_rows) = compute_pane_size(term_cols, term_rows, true);
        Self {
            default_cwd,
            tabs: Vec::new(),
            expanded_tabs: HashSet::new(),
            nav_items: Vec::new(),
            selected: 0,
            mode: MuxMode::Nav,
            sidebar_open: true,
            modal: None,
            active_pane_id: None,
            parser: vt100::Parser::new(pane_rows, pane_cols, DEFAULT_SCROLLBACK),
            pane_cols,
            pane_rows,
            inspected_sub_result: None,
            artifact_scroll: 0,
            status_notice: None,
            exit_action: None,
        }
    }

    pub(crate) fn selected_entry(&self) -> Option<&NavEntry> {
        self.nav_items.get(self.selected)
    }

    pub(crate) fn selected_tab(&self) -> Option<&TabDto> {
        let tab_id = match self.selected_entry()? {
            NavEntry::Tab { tab_id } | NavEntry::Subagent { tab_id, .. } => tab_id,
        };
        self.tabs.iter().find(|t| t.id == *tab_id)
    }

    pub(crate) fn selected_subagent(&self) -> Option<(&TabDto, &SubagentPaneDto)> {
        let NavEntry::Subagent { tab_id, sub_id } = self.selected_entry()? else {
            return None;
        };
        let tab = self.tabs.iter().find(|t| t.id == *tab_id)?;
        let sub = tab.subagents.iter().find(|s| s.id == *sub_id)?;
        Some((tab, sub))
    }

    pub(crate) fn selected_pane_id(&self) -> Option<String> {
        match self.selected_entry()? {
            NavEntry::Tab { tab_id } => self
                .tabs
                .iter()
                .find(|t| t.id == *tab_id)
                .map(|t| t.pane_id.clone()),
            NavEntry::Subagent { tab_id, sub_id } => self
                .tabs
                .iter()
                .find(|t| t.id == *tab_id)
                .and_then(|t| t.subagents.iter().find(|s| s.id == *sub_id))
                .and_then(|s| s.pane_id.clone()),
        }
    }

    /// Apply one background SSE/PTY update from the daemon bridge.
    pub(crate) fn apply_update(&mut self, update: MuxUiUpdate, backend: &dyn MuxUiBackend) {
        match update {
            MuxUiUpdate::TabsSnapshot(tabs) => {
                self.replace_tabs(tabs);
                self.sync_attachment(backend);
            }
            MuxUiUpdate::MuxEvent(env) => self.apply_mux_event(env.event, backend),
            MuxUiUpdate::PtyReset {
                pane_id,
                cols,
                rows,
                initial_state,
            } => {
                if self.active_pane_id.as_deref() == Some(pane_id.as_str()) {
                    let c = cols.max(1);
                    let r = rows.max(1);
                    self.parser = vt100::Parser::new(r, c, DEFAULT_SCROLLBACK);
                    self.parser.process(&initial_state);
                    if c != self.pane_cols || r != self.pane_rows {
                        self.parser.set_size(self.pane_rows, self.pane_cols);
                    }
                }
            }
            MuxUiUpdate::PtyBytes { pane_id, bytes } => {
                if self.active_pane_id.as_deref() == Some(pane_id.as_str()) {
                    self.parser.process(&bytes);
                }
            }
            MuxUiUpdate::PtyClosed { pane_id } => {
                if self.active_pane_id.as_deref() == Some(pane_id.as_str()) {
                    self.status_notice = Some(format!("Pane `{pane_id}` closed"));
                    self.mode = MuxMode::Nav;
                }
            }
            MuxUiUpdate::Error(msg) => {
                self.status_notice = Some(msg);
            }
        }
    }

    fn apply_mux_event(&mut self, event: MuxEvent, backend: &dyn MuxUiBackend) {
        match event {
            MuxEvent::TabCreated { tab } | MuxEvent::TabUpdated { tab } => {
                let exited_notice = if matches!(tab.status, TabStatus::Exited | TabStatus::Error)
                    && self.selected_tab().is_some_and(|sel| sel.id == tab.id)
                {
                    let code_info = tab
                        .exit_code
                        .map_or_else(String::new, |c| format!(" (code {c})"));
                    Some(format!(
                        "Tab #{} {} exited{code_info} — press [x] to close or [n] for new tab",
                        tab.index, tab.title
                    ))
                } else {
                    None
                };
                self.upsert_tab(tab);
                self.sync_attachment(backend);
                if let Some(notice) = exited_notice {
                    if self.mode == MuxMode::Attached {
                        self.mode = MuxMode::Nav;
                    }
                    self.status_notice = Some(notice);
                }
            }
            MuxEvent::TabClosed { tab_id } => {
                self.tabs.retain(|t| t.id != tab_id);
                self.expanded_tabs.remove(&tab_id);
                self.rebuild_nav_preserving_selection();
                self.sync_attachment(backend);
            }
            MuxEvent::SubagentUpdated { tab_id, subagent } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    if let Some(slot) = tab.subagents.iter_mut().find(|s| s.id == subagent.id) {
                        *slot = subagent;
                    } else {
                        tab.subagents.push(subagent);
                        self.expanded_tabs.insert(tab_id);
                    }
                }
                self.rebuild_nav_preserving_selection();
                self.refresh_sub_result_if_needed(backend);
            }
            MuxEvent::ChatMessage { tab_id, entry } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.chat_history.push(entry);
                }
            }
            MuxEvent::HookReceived { .. } => {}
        }
    }

    fn replace_tabs(&mut self, mut tabs: Vec<TabDto>) {
        tabs.sort_by_key(|t| t.index);
        for tab in &tabs {
            if !tab.subagents.is_empty() {
                self.expanded_tabs.insert(tab.id.clone());
            }
        }
        self.tabs = tabs;
        self.rebuild_nav_preserving_selection();
    }

    fn upsert_tab(&mut self, tab: TabDto) {
        if !tab.subagents.is_empty() {
            self.expanded_tabs.insert(tab.id.clone());
        }
        if let Some(slot) = self.tabs.iter_mut().find(|t| t.id == tab.id) {
            *slot = tab;
        } else {
            self.tabs.push(tab);
            self.tabs.sort_by_key(|t| t.index);
        }
        self.rebuild_nav_preserving_selection();
    }

    fn rebuild_nav_preserving_selection(&mut self) {
        let prev = self.selected_entry().cloned();
        self.nav_items.clear();
        for tab in &self.tabs {
            self.nav_items.push(NavEntry::Tab {
                tab_id: tab.id.clone(),
            });
            if self.expanded_tabs.contains(&tab.id) {
                for sub in &tab.subagents {
                    self.nav_items.push(NavEntry::Subagent {
                        tab_id: tab.id.clone(),
                        sub_id: sub.id.clone(),
                    });
                }
            }
        }
        if let Some(prev_entry) = prev
            && let Some(pos) = self.nav_items.iter().position(|e| *e == prev_entry)
        {
            self.selected = pos;
        } else if self.selected >= self.nav_items.len() {
            self.selected = self.nav_items.len().saturating_sub(1);
        }
    }

    /// Update viewport dimensions on terminal resize or sidebar toggle and resize active PTY.
    pub(crate) fn update_viewport(
        &mut self,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) {
        let (cols, rows) = compute_pane_size(term_cols, term_rows, self.sidebar_open);
        if cols == self.pane_cols && rows == self.pane_rows {
            return;
        }
        self.pane_cols = cols;
        self.pane_rows = rows;
        self.parser.set_size(rows, cols);
        if let Some(pane_id) = self.active_pane_id.as_deref() {
            let _ = backend.resize_pty(pane_id, cols, rows);
        }
    }

    /// Ensure the active PTY WS attachment or Tier A/B artifact view matches the current selection.
    pub(crate) fn sync_attachment(&mut self, backend: &dyn MuxUiBackend) {
        let desired_pane = self.selected_pane_id();
        if desired_pane != self.active_pane_id {
            self.active_pane_id.clone_from(&desired_pane);
            self.parser = vt100::Parser::new(self.pane_rows, self.pane_cols, DEFAULT_SCROLLBACK);
            if let Some(pane_id) = desired_pane {
                if let Err(err) = backend.attach_pane(&pane_id, self.pane_cols, self.pane_rows) {
                    self.status_notice = Some(err);
                }
            } else {
                backend.detach_pane();
                if self.mode == MuxMode::Attached {
                    self.mode = MuxMode::Nav;
                }
            }
        }
        self.refresh_sub_result_if_needed(backend);
    }

    fn refresh_sub_result_if_needed(&mut self, backend: &dyn MuxUiBackend) {
        if let Some(NavEntry::Subagent { tab_id, sub_id }) = self.selected_entry().cloned() {
            let has_pty = self.selected_pane_id().is_some();
            if has_pty {
                self.inspected_sub_result = None;
                return;
            }
            if let Ok(res) = backend.sub_result(&tab_id, &sub_id) {
                self.inspected_sub_result = Some(res);
            }
        } else {
            self.inspected_sub_result = None;
            self.artifact_scroll = 0;
        }
    }

    /// Handle one crossterm terminal event.
    pub(crate) fn handle_terminal_event(
        &mut self,
        event: Event,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) {
        match event {
            Event::Resize(cols, rows) => self.update_viewport(cols, rows, backend),
            Event::Paste(text) => self.handle_paste(&text, backend),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.status_notice = None;
                if self.modal.is_some() {
                    self.handle_modal_key(key, backend);
                } else if self.mode == MuxMode::Attached {
                    self.handle_attached_key(key, backend);
                } else {
                    self.handle_nav_key(key, term_cols, term_rows, backend);
                }
            }
            _ => {}
        }
    }

    fn handle_paste(&mut self, text: &str, backend: &dyn MuxUiBackend) {
        if let Some(modal) = &mut self.modal {
            match modal {
                MuxModal::NewTab(form) => {
                    if let Some(buf) = form.active_input_mut() {
                        buf.push_str(text);
                    }
                }
                MuxModal::Prompt { text: buf, .. } => buf.push_str(text),
                MuxModal::ConfirmStopDaemon => {}
            }
            return;
        }
        if self.mode == MuxMode::Attached
            && let Some(pane_id) = self.active_pane_id.as_deref()
        {
            let payload = encode_bracketed_paste(text);
            if let Err(err) = backend.send_pty_bytes(pane_id, payload) {
                self.status_notice = Some(err);
            }
        }
    }

    fn handle_attached_key(&mut self, key: KeyEvent, backend: &dyn MuxUiBackend) {
        if let Some(shortcut) = classify_attached_shortcut(key) {
            match shortcut {
                AttachedShortcut::DetachToNav => self.mode = MuxMode::Nav,
                AttachedShortcut::SwitchTabIndex(idx) => {
                    self.jump_or_spawn_index(idx, backend);
                }
                AttachedShortcut::NewTab => {
                    let cwd = self.default_cwd.to_string_lossy().into_owned();
                    self.modal = Some(MuxModal::NewTab(NewTabForm::new(&cwd)));
                }
                AttachedShortcut::DetachTui => {
                    self.exit_action = Some(MuxExitAction::Detached);
                }
            }
            return;
        }
        let Some(pane_id) = self.active_pane_id.as_deref() else {
            self.mode = MuxMode::Nav;
            return;
        };
        let bytes = encode_key_for_pty(key);
        if !bytes.is_empty()
            && let Err(err) = backend.send_pty_bytes(pane_id, bytes)
        {
            self.status_notice = Some(err);
        }
    }

    fn handle_nav_key(
        &mut self,
        key: KeyEvent,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.exit_action = Some(MuxExitAction::Detached);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.exit_action = Some(MuxExitAction::Detached),
            KeyCode::Char('Q') => self.modal = Some(MuxModal::ConfirmStopDaemon),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1, backend),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1, backend),
            KeyCode::PageDown => self.artifact_scroll = self.artifact_scroll.saturating_add(10),
            KeyCode::PageUp => self.artifact_scroll = self.artifact_scroll.saturating_sub(10),
            KeyCode::Enter | KeyCode::Char('i') => {
                let tab_exited = self.selected_subagent().is_none()
                    && self
                        .selected_tab()
                        .is_some_and(|t| matches!(t.status, TabStatus::Exited | TabStatus::Error));
                if tab_exited {
                    self.status_notice = Some(
                        "Tab has exited — press [x] to close or [n] to create a new tab".to_owned(),
                    );
                } else if self.active_pane_id.is_some() {
                    self.mode = MuxMode::Attached;
                } else {
                    self.status_notice =
                        Some("Selected item has no interactive PTY (read-only view)".to_owned());
                }
            }
            KeyCode::Char('b') => {
                self.sidebar_open = !self.sidebar_open;
                self.update_viewport(term_cols, term_rows, backend);
            }
            KeyCode::Char(' ') => self.toggle_expand_selected(),
            KeyCode::Char('n') => {
                let cwd = self.default_cwd.to_string_lossy().into_owned();
                self.modal = Some(MuxModal::NewTab(NewTabForm::new(&cwd)));
            }
            KeyCode::Char('p') => {
                if let Some(tab) = self.selected_tab() {
                    self.modal = Some(MuxModal::Prompt {
                        tab_id: tab.id.clone(),
                        text: String::new(),
                    });
                } else {
                    self.status_notice =
                        Some("No tab selected — press `n` to create one".to_owned());
                }
            }
            KeyCode::Char('x') => self.close_selected_tab(backend),
            KeyCode::Char(ch @ '0'..='9') => {
                let idx = usize::from(u8::try_from(ch as u32 - '0' as u32).unwrap_or(0));
                self.jump_or_spawn_index(idx, backend);
            }
            _ => {}
        }
    }

    fn handle_modal_key(&mut self, key: KeyEvent, backend: &dyn MuxUiBackend) {
        if key.code == KeyCode::Esc {
            self.modal = None;
            return;
        }
        let Some(modal) = self.modal.take() else {
            return;
        };
        match modal {
            MuxModal::ConfirmStopDaemon => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    if let Err(err) = backend.shutdown_daemon() {
                        self.status_notice = Some(err);
                    } else {
                        self.exit_action = Some(MuxExitAction::DaemonStopped);
                    }
                }
                _ => {}
            },
            MuxModal::Prompt { tab_id, mut text } => match key.code {
                KeyCode::Enter => {
                    let trimmed = text.trim().to_owned();
                    if !trimmed.is_empty()
                        && let Err(err) = backend.send_prompt(&tab_id, trimmed)
                    {
                        self.status_notice = Some(err);
                    }
                }
                KeyCode::Backspace => {
                    text.pop();
                    self.modal = Some(MuxModal::Prompt { tab_id, text });
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    text.push(c);
                    self.modal = Some(MuxModal::Prompt { tab_id, text });
                }
                _ => self.modal = Some(MuxModal::Prompt { tab_id, text }),
            },
            MuxModal::NewTab(form) => self.handle_new_tab_modal_key(form, key, backend),
        }
    }

    fn handle_new_tab_modal_key(
        &mut self,
        mut form: NewTabForm,
        key: KeyEvent,
        backend: &dyn MuxUiBackend,
    ) {
        match key.code {
            KeyCode::Tab | KeyCode::Down => {
                form.field = (form.field + 1) % 5;
                self.modal = Some(MuxModal::NewTab(form));
            }
            KeyCode::BackTab | KeyCode::Up => {
                form.field = (form.field + 4) % 5;
                self.modal = Some(MuxModal::NewTab(form));
            }
            KeyCode::Left if form.field == 0 => {
                let len = NewTabForm::DRIVERS.len();
                form.driver_idx = (form.driver_idx + len - 1) % len;
                self.modal = Some(MuxModal::NewTab(form));
            }
            KeyCode::Right | KeyCode::Char(' ') if form.field == 0 => {
                form.driver_idx = (form.driver_idx + 1) % NewTabForm::DRIVERS.len();
                self.modal = Some(MuxModal::NewTab(form));
            }
            KeyCode::Backspace => {
                if let Some(buf) = form.active_input_mut() {
                    buf.pop();
                }
                self.modal = Some(MuxModal::NewTab(form));
            }
            KeyCode::Enter => {
                let req = CreateTabRequest {
                    driver: form.driver(),
                    cwd: if form.cwd.trim().is_empty() {
                        self.default_cwd.to_string_lossy().into_owned()
                    } else {
                        form.cwd.trim().to_owned()
                    },
                    title: non_empty(&form.title),
                    model: non_empty(&form.model),
                    initial_prompt: non_empty(&form.prompt),
                    is_conductor: false,
                    cols: Some(self.pane_cols),
                    rows: Some(self.pane_rows),
                };
                match backend.create_tab(req) {
                    Ok(tab) => {
                        let tab_id = tab.id.clone();
                        self.upsert_tab(tab);
                        self.select_tab_by_id(&tab_id, backend);
                        self.mode = MuxMode::Attached;
                    }
                    Err(err) => {
                        self.status_notice = Some(err);
                        self.modal = Some(MuxModal::NewTab(form));
                    }
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(buf) = form.active_input_mut() {
                    buf.push(c);
                }
                self.modal = Some(MuxModal::NewTab(form));
            }
            _ => self.modal = Some(MuxModal::NewTab(form)),
        }
    }

    fn move_selection(&mut self, delta: isize, backend: &dyn MuxUiBackend) {
        if self.nav_items.is_empty() {
            return;
        }
        let len = self.nav_items.len();
        let next = if delta >= 0 {
            self.selected
                .saturating_add(delta.unsigned_abs())
                .min(len - 1)
        } else {
            self.selected.saturating_sub(delta.unsigned_abs())
        };
        if next != self.selected {
            self.selected = next;
            self.artifact_scroll = 0;
            self.sync_attachment(backend);
        }
    }

    fn toggle_expand_selected(&mut self) {
        let Some(tab_id) = self.selected_tab().map(|t| t.id.clone()) else {
            return;
        };
        if !self.expanded_tabs.remove(&tab_id) {
            self.expanded_tabs.insert(tab_id);
        }
        self.rebuild_nav_preserving_selection();
    }

    fn close_selected_tab(&mut self, backend: &dyn MuxUiBackend) {
        let Some(tab_id) = self.selected_tab().map(|t| t.id.clone()) else {
            return;
        };
        if let Err(err) = backend.close_tab(&tab_id) {
            self.status_notice = Some(err);
        }
    }

    fn jump_or_spawn_index(&mut self, idx: usize, backend: &dyn MuxUiBackend) {
        if let Some(tab_id) = self
            .tabs
            .iter()
            .find(|t| t.index == idx)
            .map(|t| t.id.clone())
        {
            self.select_tab_by_id(&tab_id, backend);
            return;
        }
        if idx == 0 {
            let req = CreateTabRequest {
                driver: AgentDriverKind::Hrn,
                cwd: self.default_cwd.to_string_lossy().into_owned(),
                title: Some("Дирижёр".to_owned()),
                model: None,
                initial_prompt: None,
                is_conductor: true,
                cols: Some(self.pane_cols),
                rows: Some(self.pane_rows),
            };
            match backend.create_tab(req) {
                Ok(tab) => {
                    let tab_id = tab.id.clone();
                    self.upsert_tab(tab);
                    self.select_tab_by_id(&tab_id, backend);
                }
                Err(err) => self.status_notice = Some(err),
            }
        }
    }

    fn select_tab_by_id(&mut self, tab_id: &str, backend: &dyn MuxUiBackend) {
        if let Some(pos) = self
            .nav_items
            .iter()
            .position(|e| matches!(e, NavEntry::Tab { tab_id: id } if id == tab_id))
        {
            self.selected = pos;
            self.sync_attachment(backend);
        }
    }
}

/// Compute `(pane_cols, pane_rows)` inside the fullscreen layout (sidebar + 1 header + 1 footer).
pub(crate) fn compute_pane_size(term_cols: u16, term_rows: u16, sidebar_open: bool) -> (u16, u16) {
    let sidebar = if sidebar_open && term_cols >= MIN_WIDTH_FOR_SIDEBAR {
        SIDEBAR_WIDTH
    } else {
        0
    };
    let cols = term_cols.saturating_sub(sidebar).max(20);
    let rows = term_rows.saturating_sub(2).max(6);
    (cols, rows)
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrn_edge_ipc::{SubagentStatus, SubagentTier, TabStatus};
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeBackend {
        attached: Mutex<Vec<String>>,
        sent_bytes: Mutex<Vec<(String, Vec<u8>)>>,
        created: Mutex<Vec<CreateTabRequest>>,
        prompts: Mutex<Vec<(String, String)>>,
        shutdowns: Mutex<usize>,
    }

    impl MuxUiBackend for FakeBackend {
        fn list_tabs(&self) -> Result<Vec<TabDto>, String> {
            Ok(Vec::new())
        }

        fn create_tab(&self, req: CreateTabRequest) -> Result<TabDto, String> {
            let mut created = self.created.lock().expect("lock");
            let idx = if req.is_conductor {
                0
            } else {
                created.len() + 1
            };
            created.push(req.clone());
            Ok(sample_tab(
                &format!("tab_{idx}"),
                idx,
                req.driver,
                req.is_conductor,
            ))
        }

        fn send_prompt(&self, tab_id: &str, prompt: String) -> Result<(), String> {
            self.prompts
                .lock()
                .expect("lock")
                .push((tab_id.to_owned(), prompt));
            Ok(())
        }

        fn close_tab(&self, _tab_id: &str) -> Result<(), String> {
            Ok(())
        }

        fn attach_pane(&self, pane_id: &str, _cols: u16, _rows: u16) -> Result<(), String> {
            self.attached.lock().expect("lock").push(pane_id.to_owned());
            Ok(())
        }

        fn detach_pane(&self) {}

        fn send_pty_bytes(&self, pane_id: &str, data: Vec<u8>) -> Result<(), String> {
            self.sent_bytes
                .lock()
                .expect("lock")
                .push((pane_id.to_owned(), data));
            Ok(())
        }

        fn resize_pty(&self, _pane_id: &str, _cols: u16, _rows: u16) -> Result<(), String> {
            Ok(())
        }

        fn sub_result(&self, tab_id: &str, sub_id: &str) -> Result<SubResultDto, String> {
            Ok(SubResultDto {
                subagent: sample_sub(tab_id, sub_id, None, SubagentTier::TierA),
                artifact_content: Some("# Done\nAll clean".to_owned()),
            })
        }

        fn shutdown_daemon(&self) -> Result<(), String> {
            *self.shutdowns.lock().expect("lock") += 1;
            Ok(())
        }
    }

    fn sample_tab(id: &str, index: usize, driver: AgentDriverKind, is_conductor: bool) -> TabDto {
        TabDto {
            id: id.to_owned(),
            index,
            title: if is_conductor {
                "Дирижёр".to_owned()
            } else {
                format!("proj-{index}")
            },
            driver,
            cwd: ".".to_owned(),
            pane_id: format!("pane_{id}"),
            is_conductor,
            status: TabStatus::Idle,
            model: None,
            cli_session_id: None,
            transcript_path: None,
            last_message: None,
            chat_history: Vec::new(),
            cols: 90,
            rows: 30,
            created_at_ms: 0,
            updated_at_ms: 0,
            exit_code: None,
            subagents: Vec::new(),
        }
    }

    fn sample_sub(
        tab_id: &str,
        sub_id: &str,
        pane_id: Option<String>,
        tier: SubagentTier,
    ) -> SubagentPaneDto {
        SubagentPaneDto {
            id: sub_id.to_owned(),
            tab_id: tab_id.to_owned(),
            pane_id,
            role: "scout".to_owned(),
            runtime: "hrn".to_owned(),
            model: None,
            tier,
            status: SubagentStatus::Completed,
            prompt_preview: "inspect crate".to_owned(),
            summary: Some("found 2 files".to_owned()),
            artifact_path: None,
            worktree_path: None,
            started_at_ms: 0,
            finished_at_ms: Some(1),
            error: None,
        }
    }

    #[test]
    fn nav_attaches_switches_tabs_spawns_conductor_and_detaches() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("."), 120, 36);
        let mut t1 = sample_tab("tab_1", 1, AgentDriverKind::Claude, false);
        t1.subagents
            .push(sample_sub("tab_1", "sub_01", None, SubagentTier::TierA));
        state.apply_update(MuxUiUpdate::TabsSnapshot(vec![t1]), &backend);
        assert_eq!(state.nav_items.len(), 2);
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_1"));

        // Enter Attached mode and forward keys, then Ctrl+] detaches back to Nav.
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Attached);
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(backend.sent_bytes.lock().expect("lock").len(), 1);
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Nav);

        // Press `0` in Nav mode to spawn Tab #0 Conductor.
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.tabs.len(), 2);
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_0"));

        // Press `q` to detach cleanly.
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.exit_action, Some(MuxExitAction::Detached));
    }

    #[test]
    fn f12_detaches_and_exited_tab_returns_to_nav() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("."), 120, 36);
        let t1 = sample_tab("tab_1", 1, AgentDriverKind::Claude, false);
        state.apply_update(MuxUiUpdate::TabsSnapshot(vec![t1.clone()]), &backend);
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Attached);

        // F12 returns to Nav mode without relying on Ctrl+].
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Nav);

        // Re-attach, then receive TabUpdated(Error) -> automatically exits Attached to Nav.
        state.handle_terminal_event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Attached);
        let mut crashed = t1;
        crashed.status = TabStatus::Error;
        crashed.exit_code = Some(1);
        state.apply_update(
            MuxUiUpdate::MuxEvent(Box::new(hrn_edge_ipc::MuxEventEnvelope {
                seq: 2,
                timestamp_ms: 1,
                event: MuxEvent::TabUpdated { tab: crashed },
            })),
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Nav);
        assert!(
            state
                .status_notice
                .as_deref()
                .is_some_and(|n| n.contains("code 1"))
        );
    }
}

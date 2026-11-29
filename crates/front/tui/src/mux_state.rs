//! Pure state machine, workspace/tab navigation tree, `Ctrl+b` prefix mode, mouse hit-testing,
//! modal forms, and backend dispatch for fullscreen `hrn-mux`.

use crate::mux::{MuxExitAction, MuxUiBackend, MuxUiUpdate};
use crate::mux_draw::{MuxHitMap, rect_contains};
use crate::mux_keys::{
    AttachedShortcut, PrefixAction, classify_attached_shortcut, classify_prefix_key,
    encode_bracketed_paste, encode_key_for_pty,
};
use crate::mux_theme::MuxPalette;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use hrn_edge_ipc::{
    AgentDriverKind, CreateTabRequest, CreateWorkspaceRequest, MuxEvent, SubResultDto,
    SubagentPaneDto, TabDto, TabStatus, WorkspaceDto,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

pub(crate) const SIDEBAR_FULL_WIDTH: u16 = 26;
pub(crate) const SIDEBAR_COMPACT_WIDTH: u16 = 5;
const MIN_WIDTH_FULL_SIDEBAR: u16 = 68;
const MIN_WIDTH_COMPACT_SIDEBAR: u16 = 48;
const DEFAULT_SCROLLBACK: usize = 1000;

/// Sidebar display density cycled via `b` or `Ctrl+b b`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SidebarView {
    Full,
    Compact,
    Hidden,
}

impl SidebarView {
    fn next(self) -> Self {
        match self {
            Self::Full => Self::Compact,
            Self::Compact => Self::Hidden,
            Self::Hidden => Self::Full,
        }
    }
}

/// Active input mode of the `hrn-mux` TUI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MuxMode {
    /// Sidebar & multiplexer shortcut navigation (`j/k/t/n/W/r/0-9/Enter/b/?/q/Q`).
    Nav,
    /// Raw keyboard passthrough directly to the active PTY pane (`F12`/`Ctrl+]`/`Ctrl+b`).
    Attached,
}

/// One selectable entry in the left sidebar navigation list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NavEntry {
    /// Project workspace grouping terminals & agents.
    Workspace { workspace_id: String },
    /// Terminal or AI agent tab inside the active workspace.
    Tab { tab_id: String },
    /// Nested flat (`depth = 1`) leaf subagent under `tab_id`.
    Subagent { tab_id: String, sub_id: String },
    /// Pinned bottom Tab `#0` Conductor (`Дирижёр`, opt-in `HRN_HUB_ADMIN=1`).
    Conductor,
}

/// Target object being renamed in the inline Rename modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RenameTarget {
    Workspace {
        workspace_id: String,
        current: String,
    },
    Tab {
        tab_id: String,
        current: String,
    },
}

/// Interactive overlay modal displayed on top of the main viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MuxModal {
    /// Create a new terminal or AI agent tab (`n` / `c`).
    NewTab(NewTabForm),
    /// Create a new project workspace (`W`).
    NewWorkspace(NewWorkspaceForm),
    /// Rename the selected workspace or tab (`r`).
    Rename { target: RenameTarget, text: String },
    /// Send a prompt via the driver's verified submit path (`p`).
    Prompt { tab_id: String, text: String },
    /// Confirm closing a workspace and all of its tabs (`x` on a workspace).
    ConfirmCloseWorkspace {
        workspace_id: String,
        name: String,
        tab_count: usize,
    },
    /// Confirm stopping the entire detached daemon (`Q`).
    ConfirmStopDaemon,
    /// Keyboard & mouse cheat sheet (`?`).
    Help,
}

/// Editable fields inside the New Tab modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewTabForm {
    pub(crate) driver_idx: usize,
    pub(crate) field: usize,
    pub(crate) workspace_id: Option<String>,
    pub(crate) workspace_label: Option<String>,
    pub(crate) cwd: String,
    pub(crate) title: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
}

impl NewTabForm {
    pub(crate) const DRIVERS: [AgentDriverKind; 5] = [
        AgentDriverKind::Hrn,
        AgentDriverKind::Shell,
        AgentDriverKind::Claude,
        AgentDriverKind::Codex,
        AgentDriverKind::Agy,
    ];

    fn new(
        default_cwd: &str,
        workspace_id: Option<String>,
        workspace_label: Option<String>,
    ) -> Self {
        Self {
            driver_idx: 0,
            field: 0,
            workspace_id,
            workspace_label,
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
            .unwrap_or(AgentDriverKind::Hrn)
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

/// Editable fields inside the New Workspace modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NewWorkspaceForm {
    pub(crate) field: usize,
    pub(crate) name: String,
    pub(crate) cwd: String,
    pub(crate) initial_driver_idx: usize,
}

impl NewWorkspaceForm {
    pub(crate) const INITIAL_DRIVERS: [Option<AgentDriverKind>; 6] = [
        Some(AgentDriverKind::Hrn),
        Some(AgentDriverKind::Shell),
        Some(AgentDriverKind::Claude),
        Some(AgentDriverKind::Codex),
        Some(AgentDriverKind::Agy),
        None,
    ];

    fn new(default_cwd: &str) -> Self {
        Self {
            field: 0,
            name: String::new(),
            cwd: default_cwd.to_owned(),
            initial_driver_idx: 0,
        }
    }

    fn initial_driver(&self) -> Option<AgentDriverKind> {
        Self::INITIAL_DRIVERS
            .get(self.initial_driver_idx)
            .copied()
            .flatten()
    }

    fn active_input_mut(&mut self) -> Option<&mut String> {
        match self.field {
            0 => Some(&mut self.name),
            1 => Some(&mut self.cwd),
            _ => None,
        }
    }
}

/// Complete client-side state for the fullscreen `hrn-mux` TUI.
pub(crate) struct MuxAppState {
    pub(crate) default_cwd: PathBuf,
    pub(crate) workspaces: Vec<WorkspaceDto>,
    pub(crate) active_workspace_id: Option<String>,
    pub(crate) last_tab_per_workspace: HashMap<String, String>,
    pub(crate) tabs: Vec<TabDto>,
    pub(crate) expanded_tabs: HashSet<String>,
    pub(crate) nav_items: Vec<NavEntry>,
    pub(crate) selected: usize,
    pub(crate) mode: MuxMode,
    pub(crate) prefix_active: bool,
    pub(crate) sidebar_view: SidebarView,
    pub(crate) modal: Option<MuxModal>,
    pub(crate) active_pane_id: Option<String>,
    pub(crate) parser: vt100::Parser,
    pub(crate) pane_cols: u16,
    pub(crate) pane_rows: u16,
    pub(crate) inspected_sub_result: Option<SubResultDto>,
    pub(crate) artifact_scroll: u16,
    pub(crate) status_notice: Option<String>,
    pub(crate) exit_action: Option<MuxExitAction>,
    pub(crate) hit_map: MuxHitMap,
    pub(crate) palette: MuxPalette,
}

impl MuxAppState {
    pub(crate) fn new(default_cwd: PathBuf, term_cols: u16, term_rows: u16) -> Self {
        let (pane_cols, pane_rows) = compute_pane_size(term_cols, term_rows, SidebarView::Full);
        let mut state = Self {
            default_cwd,
            workspaces: Vec::new(),
            active_workspace_id: None,
            last_tab_per_workspace: HashMap::new(),
            tabs: Vec::new(),
            expanded_tabs: HashSet::new(),
            nav_items: Vec::new(),
            selected: 0,
            mode: MuxMode::Nav,
            prefix_active: false,
            sidebar_view: SidebarView::Full,
            modal: None,
            active_pane_id: None,
            parser: vt100::Parser::new(pane_rows, pane_cols, DEFAULT_SCROLLBACK),
            pane_cols,
            pane_rows,
            inspected_sub_result: None,
            artifact_scroll: 0,
            status_notice: None,
            exit_action: None,
            hit_map: MuxHitMap::default(),
            palette: MuxPalette::current(),
        };
        state.rebuild_nav_preserving_selection();
        state
    }

    pub(crate) fn effective_sidebar_width(&self, body_width: u16) -> u16 {
        sidebar_width_for(body_width, self.sidebar_view)
    }

    pub(crate) fn active_workspace(&self) -> Option<&WorkspaceDto> {
        let id = self.active_workspace_id.as_deref()?;
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub(crate) fn workspace_tabs(&self, workspace_id: &str) -> Vec<&TabDto> {
        self.tabs
            .iter()
            .filter(|t| !t.is_conductor && t.workspace_id.as_deref() == Some(workspace_id))
            .collect()
    }

    pub(crate) fn active_workspace_tabs(&self) -> Vec<&TabDto> {
        if let Some(ws_id) = self.active_workspace_id.as_deref() {
            self.workspace_tabs(ws_id)
        } else {
            self.tabs.iter().filter(|t| !t.is_conductor).collect()
        }
    }

    pub(crate) fn conductor_tab(&self) -> Option<&TabDto> {
        self.tabs.iter().find(|t| t.is_conductor)
    }

    pub(crate) fn selected_entry(&self) -> Option<&NavEntry> {
        self.nav_items.get(self.selected)
    }

    /// Tab currently displayed in the main viewport and highlighted in the top tab bar.
    pub(crate) fn displayed_tab(&self) -> Option<&TabDto> {
        match self.selected_entry()? {
            NavEntry::Tab { tab_id } | NavEntry::Subagent { tab_id, .. } => {
                self.tabs.iter().find(|t| t.id == *tab_id)
            }
            NavEntry::Conductor => self.conductor_tab(),
            NavEntry::Workspace { workspace_id } => self.preferred_tab_in_workspace(workspace_id),
        }
    }

    fn preferred_tab_in_workspace(&self, workspace_id: &str) -> Option<&TabDto> {
        if let Some(last_id) = self.last_tab_per_workspace.get(workspace_id)
            && let Some(tab) = self.tabs.iter().find(|t| {
                !t.is_conductor
                    && t.id == *last_id
                    && t.workspace_id.as_deref() == Some(workspace_id)
            })
        {
            return Some(tab);
        }
        self.workspace_tabs(workspace_id).into_iter().next()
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
            NavEntry::Subagent { tab_id, sub_id } => self
                .tabs
                .iter()
                .find(|t| t.id == *tab_id)
                .and_then(|t| t.subagents.iter().find(|s| s.id == *sub_id))
                .and_then(|s| s.pane_id.clone()),
            NavEntry::Tab { .. } | NavEntry::Conductor | NavEntry::Workspace { .. } => {
                self.displayed_tab().map(|t| t.pane_id.clone())
            }
        }
    }

    /// Apply one background SSE/PTY update from the daemon bridge.
    ///
    /// Returns `true` when visible TUI state changed and requires a redraw.
    pub(crate) fn apply_update(&mut self, update: MuxUiUpdate, backend: &dyn MuxUiBackend) -> bool {
        match update {
            MuxUiUpdate::WorkspacesSnapshot(workspaces) => {
                self.replace_workspaces(workspaces);
                self.sync_attachment(backend);
                true
            }
            MuxUiUpdate::TabsSnapshot(tabs) => {
                self.replace_tabs(tabs);
                self.sync_attachment(backend);
                true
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
                    true
                } else {
                    false
                }
            }
            MuxUiUpdate::PtyBytes { pane_id, bytes } => {
                if self.active_pane_id.as_deref() == Some(pane_id.as_str()) && !bytes.is_empty() {
                    self.parser.process(&bytes);
                    true
                } else {
                    false
                }
            }
            MuxUiUpdate::PtyClosed { pane_id } => {
                if self.active_pane_id.as_deref() == Some(pane_id.as_str()) {
                    self.status_notice = Some(format!("Pane `{pane_id}` closed"));
                    self.mode = MuxMode::Nav;
                    self.prefix_active = false;
                    true
                } else {
                    false
                }
            }
            MuxUiUpdate::Error(msg) => {
                self.status_notice = Some(msg);
                true
            }
        }
    }

    fn apply_mux_event(&mut self, event: MuxEvent, backend: &dyn MuxUiBackend) -> bool {
        match event {
            MuxEvent::WorkspaceCreated { workspace } | MuxEvent::WorkspaceUpdated { workspace } => {
                self.upsert_workspace(workspace);
                self.sync_attachment(backend);
                true
            }
            MuxEvent::WorkspaceClosed { workspace_id } => {
                self.workspaces.retain(|w| w.id != workspace_id);
                self.last_tab_per_workspace.remove(&workspace_id);
                if self.active_workspace_id.as_deref() == Some(workspace_id.as_str()) {
                    self.active_workspace_id = self.workspaces.first().map(|w| w.id.clone());
                }
                self.rebuild_nav_preserving_selection();
                self.sync_attachment(backend);
                true
            }
            MuxEvent::TabCreated { tab } | MuxEvent::TabUpdated { tab } => {
                let exited_notice = if matches!(tab.status, TabStatus::Exited | TabStatus::Error)
                    && self.displayed_tab().is_some_and(|sel| sel.id == tab.id)
                {
                    let code_info = tab
                        .exit_code
                        .map_or_else(String::new, |c| format!(" (code {c})"));
                    Some(format!(
                        "Session {} exited{code_info} — press [x] close, [a] hrn, or [t] shell",
                        tab.title
                    ))
                } else {
                    None
                };
                self.upsert_tab(tab);
                self.sync_attachment(backend);
                if let Some(notice) = exited_notice {
                    if self.mode == MuxMode::Attached {
                        self.mode = MuxMode::Nav;
                        self.prefix_active = false;
                    }
                    self.status_notice = Some(notice);
                }
                true
            }
            MuxEvent::TabClosed { tab_id } => {
                self.tabs.retain(|t| t.id != tab_id);
                self.expanded_tabs.remove(&tab_id);
                self.last_tab_per_workspace.retain(|_, v| v != &tab_id);
                self.rebuild_nav_preserving_selection();
                self.sync_attachment(backend);
                true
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
                true
            }
            MuxEvent::ChatMessage { tab_id, entry } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.chat_history.push(entry);
                }
                false
            }
            MuxEvent::HookReceived { .. } => false,
        }
    }

    fn replace_workspaces(&mut self, mut workspaces: Vec<WorkspaceDto>) {
        let was_empty = self.workspaces.is_empty();
        workspaces.sort_by_key(|w| w.index);
        self.workspaces = workspaces;
        let still_valid = self
            .active_workspace_id
            .as_deref()
            .is_some_and(|id| self.workspaces.iter().any(|w| w.id == id));
        if !still_valid {
            self.active_workspace_id = self.workspaces.first().map(|w| w.id.clone());
        }
        self.rebuild_nav_preserving_selection();
        if was_empty
            && !self.workspaces.is_empty()
            && matches!(self.selected_entry(), Some(NavEntry::Conductor))
            && self.conductor_tab().is_none()
        {
            self.selected = 0;
        }
    }

    fn upsert_workspace(&mut self, ws: WorkspaceDto) {
        if let Some(slot) = self.workspaces.iter_mut().find(|w| w.id == ws.id) {
            *slot = ws;
        } else {
            let ws_id = ws.id.clone();
            self.workspaces.push(ws);
            self.workspaces.sort_by_key(|w| w.index);
            if self.active_workspace_id.is_none() {
                self.active_workspace_id = Some(ws_id);
            }
        }
        self.rebuild_nav_preserving_selection();
    }

    fn replace_tabs(&mut self, mut tabs: Vec<TabDto>) {
        tabs.sort_by_key(|t| t.index);
        for tab in &tabs {
            if !tab.subagents.is_empty() {
                self.expanded_tabs.insert(tab.id.clone());
            }
        }
        self.tabs = tabs;
        if self.active_workspace_id.is_none() {
            self.active_workspace_id =
                self.workspaces.first().map(|w| w.id.clone()).or_else(|| {
                    self.tabs
                        .iter()
                        .find(|t| !t.is_conductor)
                        .and_then(|t| t.workspace_id.clone())
                });
        }
        self.rebuild_nav_preserving_selection();
        // On initial snapshot with active tabs, focus the first tab in the active workspace
        // (or Tab #0 Conductor if it is the only open session).
        if matches!(
            self.selected_entry(),
            Some(NavEntry::Workspace { .. } | NavEntry::Conductor)
        ) {
            if let Some(first_tab_id) = self.active_workspace_tabs().first().map(|t| t.id.clone())
                && let Some(pos) = self
                    .nav_items
                    .iter()
                    .position(|e| matches!(e, NavEntry::Tab { tab_id } if tab_id == &first_tab_id))
            {
                self.selected = pos;
            } else if self.conductor_tab().is_some()
                && let Some(pos) = self
                    .nav_items
                    .iter()
                    .position(|e| matches!(e, NavEntry::Conductor))
            {
                self.selected = pos;
            }
        }
    }

    /// Focus the workspace matching `default_cwd` when launching or reattaching from that directory.
    pub(crate) fn focus_workspace_for_cwd(&mut self, backend: &dyn MuxUiBackend) {
        let cwd_str = self.default_cwd.to_string_lossy().into_owned();
        if let Some(ws_id) = self
            .workspaces
            .iter()
            .find(|w| paths_match(&w.cwd, &cwd_str))
            .map(|w| w.id.clone())
            && self.active_workspace_id.as_deref() != Some(ws_id.as_str())
        {
            self.activate_workspace(&ws_id, true, backend);
        }
    }

    /// Immediately enter Attached `PTY` mode on initial launch or reattach whenever a live
    /// interactive tab is displayed so typing goes straight into `hrn` without a `NAV` trap.
    pub(crate) fn attach_initial_tab(&mut self) {
        let live_tab = self
            .displayed_tab()
            .is_some_and(|t| !matches!(t.status, TabStatus::Exited | TabStatus::Error));
        if live_tab && self.active_pane_id.is_some() {
            self.mode = MuxMode::Attached;
            self.prefix_active = false;
        }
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

        for ws in &self.workspaces {
            self.nav_items.push(NavEntry::Workspace {
                workspace_id: ws.id.clone(),
            });
        }

        let ws_tab_ids: Vec<String> = self
            .active_workspace_tabs()
            .into_iter()
            .map(|t| t.id.clone())
            .collect();
        for tab_id in ws_tab_ids {
            self.nav_items.push(NavEntry::Tab {
                tab_id: tab_id.clone(),
            });
            if self.expanded_tabs.contains(&tab_id)
                && let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id)
            {
                for sub in &tab.subagents {
                    self.nav_items.push(NavEntry::Subagent {
                        tab_id: tab_id.clone(),
                        sub_id: sub.id.clone(),
                    });
                }
            }
        }
        self.nav_items.push(NavEntry::Conductor);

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
        let (cols, rows) = compute_pane_size(term_cols, term_rows, self.sidebar_view);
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
        if let Some(tab) = self.displayed_tab()
            && !tab.is_conductor
            && let Some(ws_id) = tab.workspace_id.clone()
        {
            self.last_tab_per_workspace.insert(ws_id, tab.id.clone());
        }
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
                    self.prefix_active = false;
                }
            }
        }
        self.refresh_sub_result_if_needed(backend);
    }

    fn refresh_sub_result_if_needed(&mut self, backend: &dyn MuxUiBackend) {
        if let Some(NavEntry::Subagent { tab_id, sub_id }) = self.selected_entry().cloned() {
            if self.selected_pane_id().is_some() {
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

    /// Handle one crossterm terminal event (keyboard, paste, mouse, resize).
    ///
    /// Returns `true` when visible TUI state changed and requires a redraw (pure PTY passthrough
    /// keypresses return `false` so we do not repaint twice before the child echoes bytes back).
    pub(crate) fn handle_terminal_event(
        &mut self,
        event: Event,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) -> bool {
        match event {
            Event::Resize(cols, rows) => {
                self.update_viewport(cols, rows, backend);
                true
            }
            Event::Paste(text) => self.handle_paste(&text, backend),
            Event::Mouse(mouse) => self.handle_mouse(mouse, backend),
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let had_notice = self.status_notice.take().is_some();
                let changed = if self.modal.is_some() {
                    self.handle_modal_key(key, backend);
                    true
                } else if self.mode == MuxMode::Attached {
                    self.handle_attached_key(key, term_cols, term_rows, backend)
                } else {
                    self.handle_nav_key(key, term_cols, term_rows, backend);
                    true
                };
                had_notice || changed
            }
            _ => false,
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, backend: &dyn MuxUiBackend) -> bool {
        if self.modal.is_some() {
            return false;
        }
        let col = mouse.column;
        let row = mouse.row;
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                if self.selected_subagent().is_some() {
                    self.artifact_scroll = self.artifact_scroll.saturating_sub(3);
                    return true;
                }
                false
            }
            MouseEventKind::ScrollDown => {
                if self.selected_subagent().is_some() {
                    self.artifact_scroll = self.artifact_scroll.saturating_add(3);
                    return true;
                }
                false
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.status_notice = None;
                self.prefix_active = false;
                self.handle_left_click(col, row, backend);
                true
            }
            _ => false,
        }
    }

    fn handle_left_click(&mut self, col: u16, row: u16, backend: &dyn MuxUiBackend) {
        if self
            .hit_map
            .spaces_add_rect
            .is_some_and(|r| rect_contains(r, col, row))
        {
            self.open_new_workspace_modal();
            return;
        }
        if self
            .hit_map
            .tab_bar_add_rect
            .is_some_and(|r| rect_contains(r, col, row))
        {
            self.open_new_tab_modal();
            return;
        }
        if self
            .hit_map
            .mode_pill_rect
            .is_some_and(|r| rect_contains(r, col, row))
        {
            if self.mode == MuxMode::Attached {
                self.mode = MuxMode::Nav;
            } else {
                self.try_attach_current();
            }
            return;
        }
        if let Some(ws_id) = self
            .hit_map
            .workspace_rects
            .iter()
            .find_map(|(r, id)| rect_contains(*r, col, row).then(|| id.clone()))
        {
            self.activate_workspace(&ws_id, true, backend);
            if self.active_pane_id.is_some() {
                self.try_attach_current();
            }
            return;
        }
        if let Some(tab_id) = self
            .hit_map
            .tab_bar_rects
            .iter()
            .find_map(|(r, id)| rect_contains(*r, col, row).then(|| id.clone()))
        {
            self.select_tab_by_id(&tab_id, backend);
            self.try_attach_current();
            return;
        }
        if let Some(entry) = self
            .hit_map
            .tab_sidebar_rects
            .iter()
            .find_map(|(r, e)| rect_contains(*r, col, row).then(|| e.clone()))
        {
            if let Some(pos) = self.nav_items.iter().position(|e| *e == entry) {
                self.selected = pos;
                self.sync_attachment(backend);
                if matches!(entry, NavEntry::Tab { .. }) {
                    self.try_attach_current();
                }
            }
            return;
        }
        if self
            .hit_map
            .conductor_rect
            .is_some_and(|r| rect_contains(r, col, row))
        {
            self.jump_or_spawn_conductor(true, backend);
            return;
        }
        if rect_contains(self.hit_map.main_pane_rect, col, row) && self.active_pane_id.is_some() {
            self.try_attach_current();
        }
    }

    fn handle_paste(&mut self, text: &str, backend: &dyn MuxUiBackend) -> bool {
        if let Some(modal) = &mut self.modal {
            match modal {
                MuxModal::NewTab(form) => {
                    if let Some(buf) = form.active_input_mut() {
                        buf.push_str(text);
                    }
                }
                MuxModal::NewWorkspace(form) => {
                    if let Some(buf) = form.active_input_mut() {
                        buf.push_str(text);
                    }
                }
                MuxModal::Prompt { text: buf, .. } | MuxModal::Rename { text: buf, .. } => {
                    buf.push_str(text);
                }
                MuxModal::ConfirmStopDaemon
                | MuxModal::ConfirmCloseWorkspace { .. }
                | MuxModal::Help => {}
            }
            return true;
        }
        if self.mode == MuxMode::Attached
            && let Some(pane_id) = self.active_pane_id.as_deref()
        {
            let payload = encode_bracketed_paste(text);
            if let Err(err) = backend.send_pty_bytes(pane_id, payload) {
                self.status_notice = Some(err);
                return true;
            }
        }
        false
    }

    fn handle_attached_key(
        &mut self,
        key: KeyEvent,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) -> bool {
        if self.prefix_active {
            self.prefix_active = false;
            self.dispatch_prefix_action(classify_prefix_key(key), term_cols, term_rows, backend);
            return true;
        }
        if let Some(shortcut) = classify_attached_shortcut(key) {
            match shortcut {
                AttachedShortcut::DetachToNav => self.mode = MuxMode::Nav,
                AttachedShortcut::EnterPrefix => self.prefix_active = true,
                AttachedShortcut::SwitchTabIndex(idx) => {
                    self.jump_or_spawn_workspace_slot(idx, true, backend);
                }
                AttachedShortcut::NewTab => self.open_new_tab_modal(),
                AttachedShortcut::DetachTui => {
                    self.exit_action = Some(MuxExitAction::Detached);
                }
            }
            return true;
        }
        let Some(pane_id) = self.active_pane_id.as_deref() else {
            self.mode = MuxMode::Nav;
            return true;
        };
        let bytes = encode_key_for_pty(key);
        if !bytes.is_empty()
            && let Err(err) = backend.send_pty_bytes(pane_id, bytes)
        {
            self.status_notice = Some(err);
            return true;
        }
        false
    }

    fn dispatch_prefix_action(
        &mut self,
        action: PrefixAction,
        term_cols: u16,
        term_rows: u16,
        backend: &dyn MuxUiBackend,
    ) {
        match action {
            PrefixAction::NewTab => self.open_new_tab_modal(),
            PrefixAction::QuickHrn => self.spawn_quick_driver(AgentDriverKind::Hrn, backend),
            PrefixAction::QuickShell => self.spawn_quick_driver(AgentDriverKind::Shell, backend),
            PrefixAction::NewWorkspace => self.open_new_workspace_modal(),
            PrefixAction::FocusSpaces => {
                self.mode = MuxMode::Nav;
                if let Some(ws_id) = self.active_workspace_id.as_deref()
                    && let Some(pos) = self.nav_items.iter().position(|e| {
                        matches!(e, NavEntry::Workspace { workspace_id } if workspace_id == ws_id)
                    })
                {
                    self.selected = pos;
                }
            }
            PrefixAction::DetachToNav => self.mode = MuxMode::Nav,
            PrefixAction::NextTab => self.cycle_workspace_tab(1, true, backend),
            PrefixAction::PrevTab => self.cycle_workspace_tab(-1, true, backend),
            PrefixAction::SwitchWorkspaceTab(slot) => {
                self.jump_or_spawn_workspace_slot(slot, true, backend);
            }
            PrefixAction::Conductor => self.jump_or_spawn_conductor(true, backend),
            PrefixAction::RenameActive => self.open_rename_for_displayed_tab(),
            PrefixAction::CloseActiveTab => self.close_selected(backend),
            PrefixAction::ToggleSidebar => {
                self.sidebar_view = self.sidebar_view.next();
                self.update_viewport(term_cols, term_rows, backend);
            }
            PrefixAction::DetachTui => self.exit_action = Some(MuxExitAction::Detached),
            PrefixAction::ShowHelp => self.modal = Some(MuxModal::Help),
            PrefixAction::SendLiteralCtrlB => {
                if let Some(pane_id) = self.active_pane_id.as_deref()
                    && let Err(err) = backend.send_pty_bytes(pane_id, vec![0x02])
                {
                    self.status_notice = Some(err);
                }
            }
            PrefixAction::Cancel => {}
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
            KeyCode::Char('?') => self.modal = Some(MuxModal::Help),
            KeyCode::Char('j') | KeyCode::Down => self.move_selection(1, backend),
            KeyCode::Char('k') | KeyCode::Up => self.move_selection(-1, backend),
            KeyCode::Char('l' | ']') | KeyCode::Right => {
                self.cycle_workspace_tab(1, false, backend);
            }
            KeyCode::Char('h' | '[') | KeyCode::Left => {
                self.cycle_workspace_tab(-1, false, backend);
            }
            KeyCode::PageDown => self.artifact_scroll = self.artifact_scroll.saturating_add(10),
            KeyCode::PageUp => self.artifact_scroll = self.artifact_scroll.saturating_sub(10),
            KeyCode::Enter | KeyCode::Char('i') => self.activate_selected_in_nav(backend),
            KeyCode::Char('b') => {
                self.sidebar_view = self.sidebar_view.next();
                self.update_viewport(term_cols, term_rows, backend);
            }
            KeyCode::Char(' ') => self.toggle_expand_selected(),
            KeyCode::Char('a') => self.spawn_quick_driver(AgentDriverKind::Hrn, backend),
            KeyCode::Char('t') => self.spawn_quick_driver(AgentDriverKind::Shell, backend),
            KeyCode::Char('n' | 'c') => self.open_new_tab_modal(),
            KeyCode::Char('W') => self.open_new_workspace_modal(),
            KeyCode::Char('r') => self.open_rename_for_selection(),
            KeyCode::Char('p') => self.open_prompt_modal(),
            KeyCode::Char('x') => self.close_selected(backend),
            KeyCode::Char(ch @ '0'..='9') => {
                let idx = usize::from(u8::try_from(ch as u32 - '0' as u32).unwrap_or(0));
                self.jump_or_spawn_workspace_slot(idx, false, backend);
            }
            _ => {}
        }
    }

    fn activate_selected_in_nav(&mut self, backend: &dyn MuxUiBackend) {
        match self.selected_entry().cloned() {
            Some(NavEntry::Conductor) => self.jump_or_spawn_conductor(true, backend),
            Some(NavEntry::Workspace { workspace_id }) => {
                self.activate_workspace(&workspace_id, false, backend);
                if self.active_pane_id.is_some() {
                    self.try_attach_current();
                } else {
                    self.status_notice = Some(
                        "Workspace is empty — press [a] hrn, [t] shell, or [n] choose".to_owned(),
                    );
                }
            }
            Some(NavEntry::Tab { .. } | NavEntry::Subagent { .. }) => self.try_attach_current(),
            None => self.open_new_tab_modal(),
        }
    }

    fn try_attach_current(&mut self) {
        let tab_exited = self.selected_subagent().is_none()
            && self
                .displayed_tab()
                .is_some_and(|t| matches!(t.status, TabStatus::Exited | TabStatus::Error));
        if tab_exited {
            self.status_notice =
                Some("Session has exited — press [x] close, [a] hrn, or [t] shell".to_owned());
        } else if self.active_pane_id.is_some() {
            self.mode = MuxMode::Attached;
            self.prefix_active = false;
        } else {
            self.status_notice =
                Some("Selected item has no interactive PTY (read-only view)".to_owned());
        }
    }

    fn open_new_tab_modal(&mut self) {
        let (ws_id, ws_label, cwd) = match self.active_workspace() {
            Some(ws) => (
                Some(ws.id.clone()),
                Some(match &ws.git_branch {
                    Some(b) => format!("{} ({b})", ws.name),
                    None => ws.name.clone(),
                }),
                ws.cwd.clone(),
            ),
            None => (None, None, self.default_cwd.to_string_lossy().into_owned()),
        };
        self.modal = Some(MuxModal::NewTab(NewTabForm::new(&cwd, ws_id, ws_label)));
    }

    fn open_new_workspace_modal(&mut self) {
        let cwd = self.default_cwd.to_string_lossy().into_owned();
        self.modal = Some(MuxModal::NewWorkspace(NewWorkspaceForm::new(&cwd)));
    }

    fn open_prompt_modal(&mut self) {
        if let Some(tab) = self.displayed_tab() {
            self.modal = Some(MuxModal::Prompt {
                tab_id: tab.id.clone(),
                text: String::new(),
            });
        } else {
            self.status_notice =
                Some("No session selected — press [a] hrn, [t] shell, or [n] choose".to_owned());
        }
    }

    fn open_rename_for_selection(&mut self) {
        match self.selected_entry().cloned() {
            Some(NavEntry::Workspace { workspace_id }) => {
                if let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id) {
                    self.modal = Some(MuxModal::Rename {
                        target: RenameTarget::Workspace {
                            workspace_id: ws.id.clone(),
                            current: ws.name.clone(),
                        },
                        text: ws.name.clone(),
                    });
                }
            }
            _ => self.open_rename_for_displayed_tab(),
        }
    }

    fn open_rename_for_displayed_tab(&mut self) {
        if let Some(tab) = self.displayed_tab() {
            self.modal = Some(MuxModal::Rename {
                target: RenameTarget::Tab {
                    tab_id: tab.id.clone(),
                    current: tab.title.clone(),
                },
                text: tab.title.clone(),
            });
        } else if let Some(ws) = self.active_workspace() {
            self.modal = Some(MuxModal::Rename {
                target: RenameTarget::Workspace {
                    workspace_id: ws.id.clone(),
                    current: ws.name.clone(),
                },
                text: ws.name.clone(),
            });
        } else {
            self.status_notice = Some("Nothing selected to rename".to_owned());
        }
    }

    fn spawn_quick_driver(&mut self, driver: AgentDriverKind, backend: &dyn MuxUiBackend) {
        let (ws_id, cwd) = match self.active_workspace() {
            Some(ws) => (Some(ws.id.clone()), ws.cwd.clone()),
            None => (None, self.default_cwd.to_string_lossy().into_owned()),
        };
        let req = CreateTabRequest {
            driver,
            cwd,
            workspace_id: ws_id,
            title: None,
            model: None,
            initial_prompt: None,
            is_conductor: false,
            cols: Some(self.pane_cols),
            rows: Some(self.pane_rows),
        };
        match backend.create_tab(req) {
            Ok(tab) => {
                let tab_id = tab.id.clone();
                if let Some(ws) = tab.workspace_id.clone() {
                    self.active_workspace_id = Some(ws);
                }
                self.upsert_tab(tab);
                self.select_tab_by_id(&tab_id, backend);
                self.mode = MuxMode::Attached;
                self.prefix_active = false;
            }
            Err(err) => self.status_notice = Some(err),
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
            MuxModal::Help => {
                if !matches!(key.code, KeyCode::Char('?' | 'q') | KeyCode::Enter) {
                    self.modal = Some(MuxModal::Help);
                }
            }
            MuxModal::ConfirmStopDaemon => {
                if matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter) {
                    match backend.shutdown_daemon() {
                        Ok(()) => self.exit_action = Some(MuxExitAction::DaemonStopped),
                        Err(err) => self.status_notice = Some(err),
                    }
                }
            }
            MuxModal::ConfirmCloseWorkspace { workspace_id, .. } => {
                if matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter)
                    && let Err(err) = backend.close_workspace(&workspace_id)
                {
                    self.status_notice = Some(err);
                }
            }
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
            MuxModal::Rename { target, text } => {
                self.handle_rename_modal_key(target, text, key, backend);
            }
            MuxModal::NewTab(form) => self.handle_new_tab_modal_key(form, key, backend),
            MuxModal::NewWorkspace(form) => self.handle_new_workspace_modal_key(form, key, backend),
        }
    }

    fn handle_rename_modal_key(
        &mut self,
        target: RenameTarget,
        mut text: String,
        key: KeyEvent,
        backend: &dyn MuxUiBackend,
    ) {
        match key.code {
            KeyCode::Enter => {
                let trimmed = text.trim().to_owned();
                if trimmed.is_empty() {
                    self.status_notice = Some("Name cannot be empty".to_owned());
                    self.modal = Some(MuxModal::Rename { target, text });
                    return;
                }
                match target {
                    RenameTarget::Workspace { workspace_id, .. } => {
                        match backend.rename_workspace(&workspace_id, trimmed) {
                            Ok(ws) => self.upsert_workspace(ws),
                            Err(err) => self.status_notice = Some(err),
                        }
                    }
                    RenameTarget::Tab { tab_id, .. } => {
                        match backend.rename_tab(&tab_id, trimmed) {
                            Ok(tab) => self.upsert_tab(tab),
                            Err(err) => self.status_notice = Some(err),
                        }
                    }
                }
            }
            KeyCode::Backspace => {
                text.pop();
                self.modal = Some(MuxModal::Rename { target, text });
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                text.push(c);
                self.modal = Some(MuxModal::Rename { target, text });
            }
            _ => self.modal = Some(MuxModal::Rename { target, text }),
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
            KeyCode::Char(ch @ '1'..='5') if form.field == 0 => {
                form.driver_idx = usize::from(u8::try_from(ch as u32 - '1' as u32).unwrap_or(0));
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
                    workspace_id: form.workspace_id.clone(),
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
                        if let Some(ws) = tab.workspace_id.clone() {
                            self.active_workspace_id = Some(ws);
                        }
                        self.upsert_tab(tab);
                        self.select_tab_by_id(&tab_id, backend);
                        self.mode = MuxMode::Attached;
                        self.prefix_active = false;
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

    fn handle_new_workspace_modal_key(
        &mut self,
        mut form: NewWorkspaceForm,
        key: KeyEvent,
        backend: &dyn MuxUiBackend,
    ) {
        match key.code {
            KeyCode::Tab | KeyCode::Down => {
                form.field = (form.field + 1) % 3;
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            KeyCode::BackTab | KeyCode::Up => {
                form.field = (form.field + 2) % 3;
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            KeyCode::Left if form.field == 2 => {
                let len = NewWorkspaceForm::INITIAL_DRIVERS.len();
                form.initial_driver_idx = (form.initial_driver_idx + len - 1) % len;
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            KeyCode::Right | KeyCode::Char(' ') if form.field == 2 => {
                form.initial_driver_idx =
                    (form.initial_driver_idx + 1) % NewWorkspaceForm::INITIAL_DRIVERS.len();
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            KeyCode::Backspace => {
                if let Some(buf) = form.active_input_mut() {
                    buf.pop();
                }
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            KeyCode::Enter => {
                let cwd = if form.cwd.trim().is_empty() {
                    self.default_cwd.to_string_lossy().into_owned()
                } else {
                    form.cwd.trim().to_owned()
                };
                let req = CreateWorkspaceRequest {
                    cwd: cwd.clone(),
                    name: non_empty(&form.name),
                };
                match backend.create_workspace(req) {
                    Ok(ws) => {
                        let ws_id = ws.id.clone();
                        let ws_cwd = ws.cwd.clone();
                        self.upsert_workspace(ws);
                        self.activate_workspace(&ws_id, false, backend);
                        if let Some(driver) = form.initial_driver() {
                            let tab_req = CreateTabRequest {
                                driver,
                                cwd: ws_cwd,
                                workspace_id: Some(ws_id),
                                title: None,
                                model: None,
                                initial_prompt: None,
                                is_conductor: false,
                                cols: Some(self.pane_cols),
                                rows: Some(self.pane_rows),
                            };
                            match backend.create_tab(tab_req) {
                                Ok(tab) => {
                                    let tab_id = tab.id.clone();
                                    self.upsert_tab(tab);
                                    self.select_tab_by_id(&tab_id, backend);
                                    self.mode = MuxMode::Attached;
                                    self.prefix_active = false;
                                }
                                Err(err) => self.status_notice = Some(err),
                            }
                        }
                    }
                    Err(err) => {
                        self.status_notice = Some(err);
                        self.modal = Some(MuxModal::NewWorkspace(form));
                    }
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(buf) = form.active_input_mut() {
                    buf.push(c);
                }
                self.modal = Some(MuxModal::NewWorkspace(form));
            }
            _ => self.modal = Some(MuxModal::NewWorkspace(form)),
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
            if let Some(NavEntry::Workspace { workspace_id }) = self.selected_entry().cloned()
                && self.active_workspace_id.as_deref() != Some(workspace_id.as_str())
            {
                self.active_workspace_id = Some(workspace_id);
                self.rebuild_nav_preserving_selection();
            }
            self.sync_attachment(backend);
        }
    }

    fn activate_workspace(
        &mut self,
        workspace_id: &str,
        focus_tab: bool,
        backend: &dyn MuxUiBackend,
    ) {
        self.active_workspace_id = Some(workspace_id.to_owned());
        self.rebuild_nav_preserving_selection();
        if focus_tab
            && let Some(tab_id) = self
                .preferred_tab_in_workspace(workspace_id)
                .map(|t| t.id.clone())
        {
            self.select_tab_by_id(&tab_id, backend);
            return;
        }
        if let Some(pos) = self.nav_items.iter().position(
            |e| matches!(e, NavEntry::Workspace { workspace_id: id } if id == workspace_id),
        ) {
            self.selected = pos;
        }
        self.sync_attachment(backend);
    }

    fn cycle_workspace_tab(
        &mut self,
        delta: isize,
        keep_attached: bool,
        backend: &dyn MuxUiBackend,
    ) {
        let tabs: Vec<String> = self
            .active_workspace_tabs()
            .into_iter()
            .map(|t| t.id.clone())
            .collect();
        if tabs.is_empty() {
            return;
        }
        let cur_idx = self
            .displayed_tab()
            .and_then(|t| tabs.iter().position(|id| id == &t.id))
            .unwrap_or(0);
        let len = tabs.len();
        let next_idx = if delta >= 0 {
            (cur_idx + delta.unsigned_abs()) % len
        } else {
            (cur_idx + len - (delta.unsigned_abs() % len)) % len
        };
        if let Some(next_id) = tabs.get(next_idx).cloned() {
            self.select_tab_by_id(&next_id, backend);
            if keep_attached && self.active_pane_id.is_some() {
                self.mode = MuxMode::Attached;
            }
        }
    }

    fn toggle_expand_selected(&mut self) {
        let Some(tab_id) = self.displayed_tab().map(|t| t.id.clone()) else {
            return;
        };
        if !self.expanded_tabs.remove(&tab_id) {
            self.expanded_tabs.insert(tab_id);
        }
        self.rebuild_nav_preserving_selection();
    }

    fn close_selected(&mut self, backend: &dyn MuxUiBackend) {
        if let Some(NavEntry::Workspace { workspace_id }) = self.selected_entry().cloned() {
            if let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id) {
                let tab_count = self.workspace_tabs(&workspace_id).len();
                self.modal = Some(MuxModal::ConfirmCloseWorkspace {
                    workspace_id: ws.id.clone(),
                    name: ws.name.clone(),
                    tab_count,
                });
            }
            return;
        }
        let Some(tab_id) = self.displayed_tab().map(|t| t.id.clone()) else {
            return;
        };
        if let Err(err) = backend.close_tab(&tab_id) {
            self.status_notice = Some(err);
        }
    }

    fn jump_or_spawn_workspace_slot(
        &mut self,
        slot: usize,
        keep_attached: bool,
        backend: &dyn MuxUiBackend,
    ) {
        if slot == 0 {
            self.jump_or_spawn_conductor(keep_attached, backend);
            return;
        }
        let ws_tabs = self.active_workspace_tabs();
        let target_id = ws_tabs
            .get(slot.saturating_sub(1))
            .map(|t| t.id.clone())
            .or_else(|| {
                self.tabs
                    .iter()
                    .find(|t| t.index == slot)
                    .map(|t| t.id.clone())
            });
        if let Some(tab_id) = target_id {
            self.select_tab_by_id(&tab_id, backend);
            if keep_attached && self.active_pane_id.is_some() {
                self.mode = MuxMode::Attached;
            }
        }
    }

    fn jump_or_spawn_conductor(&mut self, attach: bool, backend: &dyn MuxUiBackend) {
        if self.conductor_tab().is_some() {
            self.select_conductor(backend);
            if attach && self.active_pane_id.is_some() {
                self.mode = MuxMode::Attached;
                self.prefix_active = false;
            }
            return;
        }
        let req = CreateTabRequest {
            driver: AgentDriverKind::Hrn,
            cwd: self.default_cwd.to_string_lossy().into_owned(),
            workspace_id: None,
            title: Some("Дирижёр".to_owned()),
            model: None,
            initial_prompt: None,
            is_conductor: true,
            cols: Some(self.pane_cols),
            rows: Some(self.pane_rows),
        };
        match backend.create_tab(req) {
            Ok(tab) => {
                self.upsert_tab(tab);
                self.select_conductor(backend);
                if attach && self.active_pane_id.is_some() {
                    self.mode = MuxMode::Attached;
                    self.prefix_active = false;
                }
            }
            Err(err) => self.status_notice = Some(err),
        }
    }

    fn select_conductor(&mut self, backend: &dyn MuxUiBackend) {
        if let Some(pos) = self
            .nav_items
            .iter()
            .position(|e| matches!(e, NavEntry::Conductor))
        {
            self.selected = pos;
            self.sync_attachment(backend);
        }
    }

    fn select_tab_by_id(&mut self, tab_id: &str, backend: &dyn MuxUiBackend) {
        if let Some(tab) = self.tabs.iter().find(|t| t.id == tab_id) {
            if tab.is_conductor {
                self.select_conductor(backend);
                return;
            }
            if let Some(ws_id) = tab.workspace_id.clone()
                && self.active_workspace_id.as_deref() != Some(ws_id.as_str())
            {
                self.active_workspace_id = Some(ws_id);
                self.rebuild_nav_preserving_selection();
            }
        }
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

fn sidebar_width_for(term_cols: u16, view: SidebarView) -> u16 {
    match view {
        SidebarView::Full if term_cols >= MIN_WIDTH_FULL_SIDEBAR => SIDEBAR_FULL_WIDTH,
        SidebarView::Compact if term_cols >= MIN_WIDTH_COMPACT_SIDEBAR => SIDEBAR_COMPACT_WIDTH,
        SidebarView::Full | SidebarView::Compact | SidebarView::Hidden => 0,
    }
}

/// Compute `(pane_cols, pane_rows)` inside the fullscreen layout (sidebar + 1 tab bar + 1 footer).
pub(crate) fn compute_pane_size(
    term_cols: u16,
    term_rows: u16,
    sidebar_view: SidebarView,
) -> (u16, u16) {
    let sidebar = sidebar_width_for(term_cols, sidebar_view);
    let cols = term_cols.saturating_sub(sidebar).max(20);
    let rows = term_rows.saturating_sub(2).max(6);
    (cols, rows)
}

fn non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Compare two workspace directory paths with cross-platform normalization (trimming trailing
/// separators and matching case-insensitively on Windows).
pub(crate) fn paths_match(a: &str, b: &str) -> bool {
    let norm = |raw: &str| {
        let trimmed = raw.trim().trim_end_matches(['/', '\\']);
        #[cfg(windows)]
        {
            trimmed.replace('/', "\\").to_ascii_lowercase()
        }
        #[cfg(not(windows))]
        {
            trimmed.to_owned()
        }
    };
    let na = norm(a);
    let nb = norm(b);
    !na.is_empty() && na == nb
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux_draw::draw;
    use hrn_edge_ipc::{SubagentStatus, SubagentTier, TabStatus};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeBackend {
        attached: Mutex<Vec<String>>,
        sent_bytes: Mutex<Vec<(String, Vec<u8>)>>,
        created_tabs: Mutex<Vec<CreateTabRequest>>,
        created_workspaces: Mutex<Vec<CreateWorkspaceRequest>>,
        renamed_tabs: Mutex<Vec<(String, String)>>,
        renamed_workspaces: Mutex<Vec<(String, String)>>,
        closed_workspaces: Mutex<Vec<String>>,
        prompts: Mutex<Vec<(String, String)>>,
        shutdowns: Mutex<usize>,
    }

    impl MuxUiBackend for FakeBackend {
        fn list_workspaces(&self) -> Result<Vec<WorkspaceDto>, String> {
            Ok(Vec::new())
        }

        fn create_workspace(&self, req: CreateWorkspaceRequest) -> Result<WorkspaceDto, String> {
            let mut list = self.created_workspaces.lock().expect("lock");
            let idx = list.len() + 1;
            let name = req.name.clone().unwrap_or_else(|| format!("space-{idx}"));
            list.push(req.clone());
            Ok(sample_ws(&format!("ws_{idx}"), idx, &name, &req.cwd))
        }

        fn rename_workspace(
            &self,
            workspace_id: &str,
            name: String,
        ) -> Result<WorkspaceDto, String> {
            self.renamed_workspaces
                .lock()
                .expect("lock")
                .push((workspace_id.to_owned(), name.clone()));
            Ok(sample_ws(workspace_id, 1, &name, "."))
        }

        fn close_workspace(&self, workspace_id: &str) -> Result<(), String> {
            self.closed_workspaces
                .lock()
                .expect("lock")
                .push(workspace_id.to_owned());
            Ok(())
        }

        fn list_tabs(&self) -> Result<Vec<TabDto>, String> {
            Ok(Vec::new())
        }

        fn create_tab(&self, req: CreateTabRequest) -> Result<TabDto, String> {
            let mut created = self.created_tabs.lock().expect("lock");
            let idx = if req.is_conductor {
                0
            } else {
                created.len() + 1
            };
            created.push(req.clone());
            Ok(sample_tab(
                &format!("tab_{idx}"),
                idx,
                req.workspace_id,
                req.driver,
                req.is_conductor,
            ))
        }

        fn rename_tab(&self, tab_id: &str, title: String) -> Result<TabDto, String> {
            self.renamed_tabs
                .lock()
                .expect("lock")
                .push((tab_id.to_owned(), title.clone()));
            let mut tab = sample_tab(
                tab_id,
                1,
                Some("ws_1".to_owned()),
                AgentDriverKind::Shell,
                false,
            );
            tab.title = title;
            Ok(tab)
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

    fn sample_ws(id: &str, index: usize, name: &str, cwd: &str) -> WorkspaceDto {
        WorkspaceDto {
            id: id.to_owned(),
            index,
            name: name.to_owned(),
            cwd: cwd.to_owned(),
            git_branch: Some("main".to_owned()),
            created_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    fn sample_tab(
        id: &str,
        index: usize,
        workspace_id: Option<String>,
        driver: AgentDriverKind,
        is_conductor: bool,
    ) -> TabDto {
        TabDto {
            id: id.to_owned(),
            index,
            workspace_id,
            pane_id: format!("pane_{id}"),
            driver,
            title: if is_conductor {
                "Дирижёр".to_owned()
            } else {
                driver.as_str().to_owned()
            },
            cwd: ".".to_owned(),
            model: None,
            status: TabStatus::Idle,
            is_conductor,
            cols: 90,
            rows: 30,
            created_at_ms: 0,
            updated_at_ms: 0,
            cli_session_id: None,
            transcript_path: None,
            last_message: None,
            exit_code: None,
            chat_history: Vec::new(),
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
            worktree_path: None,
            prompt_preview: "scan".to_owned(),
            summary: Some("ok".to_owned()),
            artifact_path: None,
            error: None,
            started_at_ms: 0,
            finished_at_ms: Some(10),
        }
    }

    fn key_ev(code: KeyCode, mods: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, mods))
    }

    #[test]
    fn quick_shell_prefix_mode_and_workspace_grouping_work() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("/proj/harness"), 120, 40);
        state.apply_update(
            MuxUiUpdate::WorkspacesSnapshot(vec![
                sample_ws("ws_1", 1, "harness", "/proj/harness"),
                sample_ws("ws_2", 2, "assistant", "/proj/assistant"),
            ]),
            &backend,
        );

        // Press `t` in Nav -> spawns a Shell tab inside ws_1 and attaches.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('t'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Attached);
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_1"));
        assert_eq!(
            backend.created_tabs.lock().expect("lock")[0].driver,
            AgentDriverKind::Shell
        );
        assert_eq!(
            backend.created_tabs.lock().expect("lock")[0]
                .workspace_id
                .as_deref(),
            Some("ws_1")
        );

        // `Ctrl+b` arms prefix; `t` spawns a second Shell tab in ws_1.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        assert!(state.prefix_active);
        state.handle_terminal_event(
            key_ev(KeyCode::Char('t'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert!(!state.prefix_active);
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_2"));

        // `Ctrl+b [` cycles back to tab_1 while staying Attached.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        state.handle_terminal_event(
            key_ev(KeyCode::Char('['), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_1"));
        assert_eq!(state.mode, MuxMode::Attached);

        // `Ctrl+b Ctrl+b` forwards literal 0x02 byte to PTY.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        assert_eq!(
            backend.sent_bytes.lock().expect("lock").last(),
            Some(&("pane_tab_1".to_owned(), vec![0x02]))
        );

        // `Ctrl+b d` detaches cleanly.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        state.handle_terminal_event(
            key_ev(KeyCode::Char('d'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.exit_action, Some(MuxExitAction::Detached));
    }

    #[test]
    fn mouse_click_switches_workspaces_tabs_and_mode_pill() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("/proj/harness"), 120, 36);
        state.apply_update(
            MuxUiUpdate::WorkspacesSnapshot(vec![
                sample_ws("ws_1", 1, "harness", "/proj/harness"),
                sample_ws("ws_2", 2, "assistant", "/proj/assistant"),
            ]),
            &backend,
        );
        state.apply_update(
            MuxUiUpdate::TabsSnapshot(vec![
                sample_tab(
                    "tab_1",
                    1,
                    Some("ws_1".to_owned()),
                    AgentDriverKind::Shell,
                    false,
                ),
                sample_tab(
                    "tab_2",
                    2,
                    Some("ws_2".to_owned()),
                    AgentDriverKind::Claude,
                    false,
                ),
            ]),
            &backend,
        );

        let mut term = Terminal::new(TestBackend::new(120, 36)).expect("term");
        term.draw(|f| draw(f, &mut state)).expect("draw");

        // Click workspace 2 in the sidebar -> switches active workspace and immediately attaches tab_2!
        let ws2_rect = state
            .hit_map
            .workspace_rects
            .iter()
            .find_map(|(r, id)| (id == "ws_2").then_some(*r))
            .expect("ws_2 hit rect");
        state.handle_terminal_event(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: ws2_rect.x + 1,
                row: ws2_rect.y,
                modifiers: KeyModifiers::NONE,
            }),
            120,
            36,
            &backend,
        );
        assert_eq!(state.active_workspace_id.as_deref(), Some("ws_2"));
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_2"));
        assert_eq!(state.mode, MuxMode::Attached);

        // Click mode pill -> toggles Attached -> Nav -> Attached!
        let pill = state.hit_map.mode_pill_rect.expect("mode pill rect");
        state.handle_terminal_event(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pill.x + 1,
                row: pill.y,
                modifiers: KeyModifiers::NONE,
            }),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Nav);

        state.handle_terminal_event(
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: pill.x + 1,
                row: pill.y,
                modifiers: KeyModifiers::NONE,
            }),
            120,
            36,
            &backend,
        );
        assert_eq!(state.mode, MuxMode::Attached);
    }

    #[test]
    fn hrn_first_defaults_quick_hrn_and_initial_attach_work() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("/proj/assistant"), 120, 40);
        state.apply_update(
            MuxUiUpdate::WorkspacesSnapshot(vec![
                sample_ws("ws_1", 1, "harness", "/proj/harness"),
                sample_ws("ws_2", 2, "assistant", "/proj/assistant"),
            ]),
            &backend,
        );
        state.apply_update(
            MuxUiUpdate::TabsSnapshot(vec![
                sample_tab(
                    "tab_1",
                    1,
                    Some("ws_1".to_owned()),
                    AgentDriverKind::Hrn,
                    false,
                ),
                sample_tab(
                    "tab_2",
                    2,
                    Some("ws_2".to_owned()),
                    AgentDriverKind::Hrn,
                    false,
                ),
            ]),
            &backend,
        );
        state.focus_workspace_for_cwd(&backend);
        state.attach_initial_tab();
        assert_eq!(state.active_workspace_id.as_deref(), Some("ws_2"));
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_2"));
        assert_eq!(state.mode, MuxMode::Attached);

        // `Ctrl+b a` quick-spawns an `hrn` session in active workspace `ws_2`.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::CONTROL),
            120,
            40,
            &backend,
        );
        state.handle_terminal_event(
            key_ev(KeyCode::Char('a'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(
            backend.created_tabs.lock().expect("lock")[0].driver,
            AgentDriverKind::Hrn
        );
        assert_eq!(
            backend.created_tabs.lock().expect("lock")[0]
                .workspace_id
                .as_deref(),
            Some("ws_2")
        );

        // New Session and New Workspace modals both default to `hrn`.
        assert_eq!(
            NewTabForm::new("/proj", None, None).driver(),
            AgentDriverKind::Hrn
        );
        assert_eq!(
            NewWorkspaceForm::new("/proj").initial_driver(),
            Some(AgentDriverKind::Hrn)
        );
    }

    #[test]
    fn rename_and_sidebar_cycling_and_conductor_launch_work() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("/proj"), 120, 40);
        state.apply_update(
            MuxUiUpdate::WorkspacesSnapshot(vec![sample_ws("ws_1", 1, "proj", "/proj")]),
            &backend,
        );

        // Press `r` on workspace -> rename modal -> append "-v2" -> Enter.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('r'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert!(matches!(state.modal, Some(MuxModal::Rename { .. })));
        for c in "-v2".chars() {
            state.handle_terminal_event(
                key_ev(KeyCode::Char(c), KeyModifiers::NONE),
                120,
                40,
                &backend,
            );
        }
        state.handle_terminal_event(
            key_ev(KeyCode::Enter, KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(
            backend.renamed_workspaces.lock().expect("lock").as_slice(),
            &[("ws_1".to_owned(), "proj-v2".to_owned())]
        );

        // Press `b` cycles Full -> Compact -> Hidden -> Full.
        assert_eq!(state.sidebar_view, SidebarView::Full);
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.sidebar_view, SidebarView::Compact);
        assert_eq!(state.pane_cols, 120 - SIDEBAR_COMPACT_WIDTH);
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.sidebar_view, SidebarView::Hidden);
        assert_eq!(state.pane_cols, 120);
        state.handle_terminal_event(
            key_ev(KeyCode::Char('b'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.sidebar_view, SidebarView::Full);

        // Press `0` spawns Conductor #0.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('0'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert!(state.conductor_tab().is_some());
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_0"));
    }

    #[test]
    fn tier_a_subagent_detaches_pty_and_loads_artifact() {
        let backend = FakeBackend::default();
        let mut state = MuxAppState::new(PathBuf::from("/proj"), 120, 40);
        let mut t1 = sample_tab(
            "tab_1",
            1,
            Some("ws_1".to_owned()),
            AgentDriverKind::Hrn,
            false,
        );
        t1.subagents = vec![sample_sub("tab_1", "sub_01", None, SubagentTier::TierA)];
        state.apply_update(
            MuxUiUpdate::WorkspacesSnapshot(vec![sample_ws("ws_1", 1, "proj", "/proj")]),
            &backend,
        );
        state.apply_update(MuxUiUpdate::TabsSnapshot(vec![t1]), &backend);
        assert_eq!(state.active_pane_id.as_deref(), Some("pane_tab_1"));

        // Move down onto sub_01 -> detaches PTY and loads artifact.
        state.handle_terminal_event(
            key_ev(KeyCode::Char('j'), KeyModifiers::NONE),
            120,
            40,
            &backend,
        );
        assert_eq!(state.active_pane_id, None);
        assert!(
            state
                .inspected_sub_result
                .as_ref()
                .and_then(|r| r.artifact_content.as_deref())
                .is_some_and(|s| s.contains("All clean"))
        );
    }
}

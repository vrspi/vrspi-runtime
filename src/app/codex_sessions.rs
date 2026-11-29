//! Matches Codex panes to their conversation on disk when the hook cannot.
//! The matching itself lives in [`crate::codex_sessions`]; this owns when a
//! lookup starts, stops, and whether its answer is still wanted.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::App;

/// A Codex pane waiting to be matched to its conversation.
#[derive(Debug)]
pub(crate) struct CodexLookup {
    /// When the pane's Codex process was first seen, Unix milliseconds.
    detected_at_ms: u64,
    /// Set while a lookup thread runs; cleared to stop it early.
    running: Option<Arc<AtomicBool>>,
}
use crate::events::AppEvent;
use crate::layout::PaneId;

impl App {
    fn pane_terminal_id(&self, pane_id: PaneId) -> Option<crate::terminal::TerminalId> {
        self.state
            .workspaces
            .iter()
            .find_map(|ws| ws.pane_state(pane_id))
            .map(|pane| pane.attached_terminal_id.clone())
    }

    /// Session ids other Codex panes already hold, so one conversation is
    /// never resumed in two panes.
    fn held_codex_sessions(&self, except: &crate::terminal::TerminalId) -> HashSet<String> {
        self.state
            .terminals
            .iter()
            .filter(|(id, _)| *id != except)
            .filter_map(|(_, terminal)| codex_session_of(terminal))
            .collect()
    }

    /// Remembers when a Codex process appeared in `pane_id` and looks for its
    /// conversation, which exists already if Codex created it at startup.
    pub(super) fn note_codex_launch(&mut self, pane_id: PaneId, observed_at: Instant) {
        self.stop_codex_session_lookup(pane_id);
        let detected_at = SystemTime::now()
            .checked_sub(observed_at.elapsed())
            .unwrap_or_else(SystemTime::now);
        self.codex_session_lookups.insert(
            pane_id,
            CodexLookup {
                detected_at_ms: unix_ms(detected_at),
                running: None,
            },
        );
        self.start_codex_session_lookup(pane_id);
    }

    /// Looks for the conversation of the Codex in `pane_id`, unless it is
    /// already known, a lookup is running, or the pane's Codex was never seen
    /// starting here.
    pub(super) fn start_codex_session_lookup(&mut self, pane_id: PaneId) {
        // Unit tests drive detection events without a real Codex home; a
        // background scan of the developer's own sessions would make them
        // depend on the machine they run on.
        if cfg!(test) {
            return;
        }
        let Some(lookup) = self.codex_session_lookups.get(&pane_id) else {
            return;
        };
        if lookup.running.is_some() {
            return;
        }
        let detected_at_ms = lookup.detected_at_ms;
        let Some(terminal_id) = self.pane_terminal_id(pane_id) else {
            self.codex_session_lookups.remove(&pane_id);
            return;
        };
        let Some(terminal) = self.state.terminals.get(&terminal_id) else {
            return;
        };
        if terminal_has_session(terminal) {
            self.codex_session_lookups.remove(&pane_id);
            return;
        }
        let Some(cwd) = self
            .terminal_runtimes
            .get(&terminal_id)
            .and_then(|runtime| runtime.foreground_cwd().or_else(|| runtime.cwd()))
        else {
            return;
        };
        let Some(codex_home) = crate::codex_sessions::codex_home() else {
            return;
        };
        let pending = crate::codex_sessions::PendingPane {
            cwd,
            detected_at_ms,
        };
        let taken = self.held_codex_sessions(&terminal_id);
        let wanted = Arc::new(AtomicBool::new(true));
        let thread_wanted = Arc::clone(&wanted);
        let event_tx = self.event_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("vrspi-codex-session".into())
            .spawn(move || {
                let session_id =
                    crate::codex_sessions::discover(&codex_home, &pending, &taken, || {
                        thread_wanted.load(Ordering::Relaxed)
                    });
                let _ = event_tx.blocking_send(AppEvent::CodexSessionDiscovered {
                    pane_id,
                    session_id,
                });
            });
        match spawned {
            Ok(_) => {
                if let Some(lookup) = self.codex_session_lookups.get_mut(&pane_id) {
                    lookup.running = Some(wanted);
                }
            }
            Err(err) => tracing::warn!(%err, "could not start the codex session lookup"),
        }
    }

    pub(super) fn stop_codex_session_lookup(&mut self, pane_id: PaneId) {
        if let Some(running) = self
            .codex_session_lookups
            .remove(&pane_id)
            .and_then(|lookup| lookup.running)
        {
            running.store(false, Ordering::Relaxed);
        }
    }

    /// Records a discovered conversation as if the hook had reported it, but
    /// only if the pane still runs Codex without a session and no other pane
    /// holds that conversation.
    pub(super) fn apply_codex_session_lookup(
        &mut self,
        pane_id: PaneId,
        session_id: Option<String>,
    ) -> Vec<crate::app::actions::PaneStateUpdate> {
        // A miss keeps the pane waiting for its next finished turn.
        let Some(lookup) = self.codex_session_lookups.get_mut(&pane_id) else {
            return Vec::new();
        };
        lookup.running = None;
        let Some(session_id) = session_id else {
            return Vec::new();
        };
        let Some(terminal_id) = self.pane_terminal_id(pane_id) else {
            return Vec::new();
        };
        let still_needed = self
            .state
            .terminals
            .get(&terminal_id)
            .is_some_and(|terminal| {
                terminal.detected_agent == Some(crate::detect::Agent::Codex)
                    && !terminal_has_session(terminal)
            });
        if !still_needed {
            self.codex_session_lookups.remove(&pane_id);
            return Vec::new();
        }
        if self.held_codex_sessions(&terminal_id).contains(&session_id) {
            return Vec::new();
        }
        self.codex_session_lookups.remove(&pane_id);
        let Some(session_ref) = crate::agent_resume::AgentSessionRef::id(session_id) else {
            return Vec::new();
        };
        tracing::info!(
            pane = pane_id.raw(),
            session = %session_ref.value,
            "matched codex pane to its conversation"
        );
        self.handle_internal_event_with_pane_updates(AppEvent::AgentSessionReported {
            pane_id,
            source: crate::codex_sessions::SOURCE.to_string(),
            agent_label: crate::codex_sessions::AGENT.to_string(),
            seq: Some(unix_nanos(SystemTime::now())),
            session_ref: Some(session_ref),
            session_start_source: Some("startup".to_string()),
        })
    }
}

fn terminal_has_session(terminal: &crate::terminal::TerminalState) -> bool {
    terminal
        .hook_authority
        .as_ref()
        .is_some_and(|authority| authority.session_ref.is_some())
        || terminal.persisted_agent_session.is_some()
}

fn codex_session_of(terminal: &crate::terminal::TerminalState) -> Option<String> {
    if let Some(authority) = terminal.hook_authority.as_ref() {
        if authority.agent_label == crate::codex_sessions::AGENT {
            if let Some(session_ref) = authority.session_ref.as_ref() {
                return Some(session_ref.value.clone());
            }
        }
    }
    terminal
        .persisted_agent_session
        .as_ref()
        .filter(|session| session.agent == crate::codex_sessions::AGENT)
        .map(|session| session.session_ref.value.clone())
}

fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn unix_nanos(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
}

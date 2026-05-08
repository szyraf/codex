//! Backtracking and transcript overlay event routing.
//!
//! This file owns backtrack mode (Esc/Enter navigation in the transcript overlay) and also
//! mediates a key rendering boundary for the transcript overlay.
//!
//! Overall goal: keep the main chat view and the transcript overlay in sync while allowing
//! users to "rewind" to an earlier user-visible turn. We stage a rollback request, wait for core to
//! confirm it, then trim the local transcript to the matching history boundary. This avoids UI
//! state diverging from the agent if a rollback fails or targets a different thread.
//!
//! Backtrack operates as a small state machine:
//! - The first `Esc` in the main view "primes" the feature and captures a base thread id.
//! - A subsequent `Esc` opens the transcript overlay (`Ctrl+T`) and highlights a rewind target when
//!   there is a rewind target.
//! - `Enter` requests a rollback from core and records a `pending_rollback` guard.
//! - On rollback completion, we either finish an in-flight backtrack request or queue a
//!   rollback trim so it runs in event order with transcript inserts.
//!
//! The transcript overlay (`Ctrl+T`) renders committed transcript cells plus a render-only live
//! tail derived from the current in-flight `ChatWidget.active_cell`.
//!
//! That live tail is kept in sync during `TuiEvent::Draw` handling for `Overlay::Transcript` by
//! asking `ChatWidget` for an active-cell cache key and transcript lines and by passing them into
//! `TranscriptOverlay::sync_live_tail`. This preserves the invariant that the overlay reflects
//! both committed history and in-flight activity without changing flush or coalescing behavior.

use std::any::TypeId;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::app::App;
use crate::app_command::AppCommand;
use crate::app_event::AppEvent;
use crate::bottom_pane::SelectionAction;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionRowDisplay;
use crate::bottom_pane::SelectionViewParams;
use crate::bottom_pane::popup_consts::standard_popup_hint_line;
use crate::diff_model::FileChange;
use crate::diff_render::display_path_for;
use crate::exec_cell::ExecCell;
use crate::exec_command::strip_bash_lc_and_escape;
#[cfg(test)]
use crate::history_cell::AgentMessageCell;
use crate::history_cell::HistoryCell;
use crate::history_cell::PatchHistoryCell;
use crate::history_cell::SessionInfoCell;
use crate::history_cell::TurnDiffHistoryCell;
use crate::history_cell::UserHistoryCell;
use crate::pager_overlay::Overlay;
use crate::tui;
use crate::tui::TuiEvent;
use codex_protocol::ThreadId;
use codex_protocol::protocol::TurnDiffFileSnapshot;
use codex_protocol::user_input::TextElement;
use color_eyre::eyre::Result;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use ratatui::style::Stylize;
use ratatui::text::Line;

const NO_PREVIOUS_MESSAGE_TO_EDIT: &str = "No previous message to edit.";

/// Aggregates all backtrack-related state used by the App.
#[derive(Default)]
pub(crate) struct BacktrackState {
    /// True when Esc has primed backtrack mode in the main view.
    pub(crate) primed: bool,
    /// Session id of the base thread to rollback.
    ///
    /// If the current thread changes, backtrack selections become invalid and must be ignored.
    pub(crate) base_id: Option<ThreadId>,
    /// Index of the currently highlighted rewind target.
    ///
    /// This is an index into the filtered "rewind targets since the last session start" view,
    /// not an index into `transcript_cells`. `usize::MAX` indicates "no selection".
    pub(crate) nth_user_message: usize,
    /// True when the transcript overlay is showing a backtrack preview.
    pub(crate) overlay_preview_active: bool,
    /// Pending rollback request awaiting confirmation from core.
    ///
    /// This acts as a guardrail: once we request a rollback, we block additional backtrack
    /// submissions until core responds with either a success or failure event.
    pub(crate) pending_rollback: Option<PendingBacktrackRollback>,
}

/// A user-visible backtrack choice that can be confirmed into a rollback request.
#[derive(Debug, Clone)]
pub(crate) struct BacktrackSelection {
    /// The selected rewind target, counted from the most recent session start.
    ///
    /// This value is used both to compute the rollback depth and to trim the local transcript
    /// after core confirms the rollback.
    pub(crate) nth_user_message: usize,
    /// Composer prefill derived from the selected rewind target.
    ///
    /// This is applied immediately on selection confirmation; if the rollback fails, the prefill
    /// remains as a convenience so the user can retry or edit.
    pub(crate) prefill: String,
    /// Text elements associated with the selected rewind target.
    pub(crate) text_elements: Vec<TextElement>,
    /// Local image paths associated with the selected rewind target.
    pub(crate) local_image_paths: Vec<PathBuf>,
    /// Remote image URLs associated with the selected rewind target.
    pub(crate) remote_image_urls: Vec<String>,
}

/// An in-flight rollback requested from core.
///
/// We keep enough information to apply the corresponding local trim only if the response targets
/// the same active thread we issued the request for.
#[derive(Debug, Clone)]
pub(crate) struct PendingBacktrackRollback {
    pub(crate) selection: BacktrackSelection,
    pub(crate) thread_id: Option<ThreadId>,
}

#[derive(Clone, Debug, Default)]
struct CodeChangeStats {
    files: usize,
    added: usize,
    removed: usize,
    single_path: Option<PathBuf>,
}

impl CodeChangeStats {
    fn has_changes(&self) -> bool {
        self.files > 0 || self.added > 0 || self.removed > 0
    }

    fn label(&self, cwd: &Path) -> String {
        if !self.has_changes() {
            return "No code changes".to_string();
        }
        let subject = if let Some(path) = &self.single_path {
            display_path_for(path, cwd)
        } else {
            let noun = if self.files == 1 { "file" } else { "files" };
            format!("{} {noun}", self.files)
        };
        format!("{subject} +{} -{}", self.added, self.removed)
    }
}

#[derive(Clone, Debug, Default)]
struct RewindTurnCodeChange {
    stats: CodeChangeStats,
    unified_diff: String,
    file_snapshots: Vec<TurnDiffFileSnapshot>,
}

#[derive(Clone, Debug)]
struct RewindPoint {
    nth_user_message: usize,
    prompt: String,
    stats: CodeChangeStats,
    file_snapshots: Vec<TurnDiffFileSnapshot>,
}

impl App {
    /// Route overlay events while the transcript overlay is active.
    ///
    /// If backtrack preview is active, Esc / Left steps selection, Right steps forward, Enter
    /// confirms. Otherwise, Esc begins preview mode and all other events are forwarded to the
    /// overlay.
    pub(crate) async fn handle_backtrack_overlay_event(
        &mut self,
        tui: &mut tui::Tui,
        event: TuiEvent,
    ) -> Result<bool> {
        if self.backtrack.overlay_preview_active {
            match event {
                TuiEvent::Key(KeyEvent {
                    code: KeyCode::Esc,
                    kind: KeyEventKind::Press | KeyEventKind::Repeat,
                    ..
                }) => {
                    self.overlay_step_backtrack(tui, event)?;
                    Ok(true)
                }
                TuiEvent::Key(KeyEvent {
                    code: KeyCode::Left,
                    kind: KeyEventKind::Press | KeyEventKind::Repeat,
                    ..
                }) => {
                    self.overlay_step_backtrack(tui, event)?;
                    Ok(true)
                }
                TuiEvent::Key(KeyEvent {
                    code: KeyCode::Right,
                    kind: KeyEventKind::Press | KeyEventKind::Repeat,
                    ..
                }) => {
                    self.overlay_step_backtrack_forward(tui, event)?;
                    Ok(true)
                }
                TuiEvent::Key(KeyEvent {
                    code: KeyCode::Enter,
                    kind: KeyEventKind::Press,
                    ..
                }) => {
                    self.overlay_confirm_backtrack(tui);
                    Ok(true)
                }
                _ => {
                    self.overlay_forward_event(tui, event)?;
                    Ok(true)
                }
            }
        } else if let TuiEvent::Key(KeyEvent {
            code: KeyCode::Esc,
            kind: KeyEventKind::Press | KeyEventKind::Repeat,
            ..
        }) = event
        {
            // First Esc in transcript overlay: begin backtrack preview at latest rewind target.
            self.begin_overlay_backtrack_preview(tui);
            Ok(true)
        } else {
            // Not in backtrack mode: forward events to the overlay widget.
            self.overlay_forward_event(tui, event)?;
            Ok(true)
        }
    }

    /// Handle global Esc presses for backtracking when no overlay is present.
    pub(crate) fn handle_backtrack_esc_key(&mut self, tui: &mut tui::Tui) {
        if !self.chat_widget.composer_is_empty() {
            return;
        }

        if !self.backtrack.primed {
            self.prime_backtrack();
        } else if self.overlay.is_none() {
            self.open_backtrack_preview(tui);
        } else if self.backtrack.overlay_preview_active {
            self.step_backtrack_and_highlight(tui);
        }
    }

    /// Open the rewind picker directly from UI commands such as `/rewind`.
    pub(crate) fn open_rewind_picker(&mut self, tui: &mut tui::Tui) {
        if self.overlay.is_some() {
            return;
        }

        let points = self.rewind_points();
        if points.is_empty() {
            self.reset_backtrack_state();
            self.chat_widget
                .add_info_message(NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(), /*hint*/ None);
            tui.frame_requester().schedule_frame();
            return;
        }

        // `/rewind` uses the selection popups, not the Esc backtrack state machine. Keep a thread
        // guard for the eventual rollback, but do not mark backtrack as primed: otherwise the
        // global key handler may clear this state when Enter is pressed inside the popup.
        self.backtrack.primed = false;
        self.backtrack.base_id = self.chat_widget.thread_id();
        self.backtrack.nth_user_message = usize::MAX;
        self.chat_widget.clear_esc_backtrack_hint();

        let current_idx = points.len();
        let cwd = self.chat_widget.config_ref().cwd.clone();
        let mut items = Vec::with_capacity(points.len() + 1);
        for point in points {
            let nth_user_message = point.nth_user_message;
            let prompt = rewind_prompt_label(&point.prompt);
            let actions: Vec<SelectionAction> = vec![Box::new(move |tx| {
                tx.send(AppEvent::OpenRewindConfirmation { nth_user_message });
            })];
            items.push(SelectionItem {
                name: prompt,
                description: Some(point.stats.label(&cwd)),
                actions,
                dismiss_on_select: true,
                search_value: Some(point.prompt),
                ..Default::default()
            });
        }
        items.push(SelectionItem {
            name: "(current)".to_string(),
            description: Some("Current conversation state".to_string()),
            dismiss_on_select: true,
            ..Default::default()
        });

        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Rewind".to_string()),
            subtitle: Some("Choose a message to restore to the point before it.".to_string()),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            is_searchable: true,
            search_placeholder: Some("Search messages".to_string()),
            row_display: SelectionRowDisplay::SingleLine,
            initial_selected_idx: Some(current_idx),
            ..Default::default()
        });
        tui.frame_requester().schedule_frame();
    }

    pub(crate) fn open_rewind_confirmation(&mut self, nth_user_message: usize, tui: &mut tui::Tui) {
        let Some(point) = self
            .rewind_points()
            .into_iter()
            .find(|point| point.nth_user_message == nth_user_message)
        else {
            self.chat_widget
                .add_error_message("Selected rewind point is no longer available.".to_string());
            tui.frame_requester().schedule_frame();
            return;
        };

        let has_code = !point.file_snapshots.is_empty();
        let stats_label = point.stats.label(&self.chat_widget.config_ref().cwd);
        let prompt = rewind_prompt_label(&point.prompt);
        let mut items = Vec::new();

        if has_code {
            for (name, restore_code, restore_conversation, description) in [
                (
                    "Restore code and conversation",
                    true,
                    true,
                    format!("{stats_label}; rewind the conversation"),
                ),
                (
                    "Restore conversation",
                    false,
                    true,
                    "Keep files as-is".to_string(),
                ),
                (
                    "Restore code",
                    true,
                    false,
                    format!("{stats_label}; keep the conversation as-is"),
                ),
            ] {
                let actions: Vec<SelectionAction> = vec![Box::new(move |tx| {
                    tx.send(AppEvent::ApplyRewind {
                        nth_user_message,
                        restore_code,
                        restore_conversation,
                    });
                })];
                items.push(SelectionItem {
                    name: name.to_string(),
                    description: Some(description),
                    actions,
                    dismiss_on_select: true,
                    ..Default::default()
                });
            }
        } else {
            let actions: Vec<SelectionAction> = vec![Box::new(move |tx| {
                tx.send(AppEvent::ApplyRewind {
                    nth_user_message,
                    restore_code: false,
                    restore_conversation: true,
                });
            })];
            items.push(SelectionItem {
                name: "Restore conversation".to_string(),
                description: Some("Rewind the conversation to this point.".to_string()),
                actions,
                dismiss_on_select: true,
                ..Default::default()
            });
        }
        items.push(SelectionItem {
            name: "Never mind".to_string(),
            dismiss_on_select: true,
            ..Default::default()
        });

        self.chat_widget.show_selection_view(SelectionViewParams {
            title: Some("Rewind".to_string()),
            subtitle: Some(format!("Restore to before: {prompt}")),
            footer_note: has_code.then(|| {
                Line::from(
                    "Code restore uses recorded file snapshots and overwrites later edits to those files."
                        .dim(),
                )
            }),
            footer_hint: Some(standard_popup_hint_line()),
            items,
            initial_selected_idx: Some(0),
            ..Default::default()
        });
        tui.frame_requester().schedule_frame();
    }

    pub(crate) fn apply_rewind(
        &mut self,
        nth_user_message: usize,
        restore_code: bool,
        restore_conversation: bool,
        tui: &mut tui::Tui,
    ) {
        if !self.rewind_target_is_current(nth_user_message) {
            self.chat_widget
                .add_error_message("Selected rewind point is no longer valid.".to_string());
            tui.frame_requester().schedule_frame();
            return;
        }

        let selection = if restore_conversation {
            match self.backtrack_selection(nth_user_message) {
                Some(selection) => Some(selection),
                None => {
                    self.chat_widget
                        .add_error_message("Selected rewind point is no longer valid.".to_string());
                    tui.frame_requester().schedule_frame();
                    return;
                }
            }
        } else {
            None
        };

        if restore_code && let Err(message) = self.restore_code_to_rewind_point(nth_user_message) {
            self.chat_widget.add_error_message(message);
            tui.frame_requester().schedule_frame();
            return;
        }

        if restore_conversation {
            if let Some(selection) = selection {
                self.apply_backtrack_rollback(selection);
            }
        } else if restore_code {
            self.chat_widget
                .add_info_message("Code restored for selected rewind point.".to_string(), None);
        }

        tui.frame_requester().schedule_frame();
    }

    /// Stage a backtrack and request thread history from the agent.
    ///
    /// We send the rollback request immediately, but we only mutate the transcript after core
    /// confirms success so the UI cannot get ahead of the actual thread state.
    ///
    /// The composer prefill is applied immediately as a UX convenience; it does not imply that
    /// core has accepted the rollback.
    pub(crate) fn apply_backtrack_rollback(&mut self, selection: BacktrackSelection) {
        let target_total = rewind_target_count(&self.transcript_cells);
        if target_total == 0 {
            return;
        }

        if self.backtrack.pending_rollback.is_some() {
            self.chat_widget
                .add_error_message("Backtrack rollback already in progress.".to_string());
            return;
        }

        let num_turns = target_total.saturating_sub(selection.nth_user_message);
        let num_turns = u32::try_from(num_turns).unwrap_or(u32::MAX);
        if num_turns == 0 {
            return;
        }

        let prefill = selection.prefill.clone();
        let text_elements = selection.text_elements.clone();
        let local_image_paths = selection.local_image_paths.clone();
        let remote_image_urls = selection.remote_image_urls.clone();
        let has_remote_image_urls = !remote_image_urls.is_empty();
        self.backtrack.pending_rollback = Some(PendingBacktrackRollback {
            selection,
            thread_id: self.chat_widget.thread_id(),
        });
        self.chat_widget
            .submit_op(AppCommand::thread_rollback(num_turns));
        self.chat_widget.set_remote_image_urls(remote_image_urls);
        if !prefill.is_empty()
            || !text_elements.is_empty()
            || !local_image_paths.is_empty()
            || has_remote_image_urls
        {
            self.chat_widget
                .set_composer_text(prefill, text_elements, local_image_paths);
        }
    }

    /// Open transcript overlay (enters alternate screen and shows full transcript).
    pub(crate) fn open_transcript_overlay(&mut self, tui: &mut tui::Tui) {
        let _ = tui.enter_alt_screen();
        self.overlay = Some(Overlay::new_transcript(
            self.transcript_cells.clone(),
            self.keymap.pager.clone(),
        ));
        tui.frame_requester().schedule_frame();
    }

    /// Close transcript overlay and restore normal UI.
    pub(crate) fn close_transcript_overlay(&mut self, tui: &mut tui::Tui) {
        let _ = tui.leave_alt_screen();
        let was_backtrack = self.backtrack.overlay_preview_active;
        if !self.deferred_history_lines.is_empty() {
            let lines = std::mem::take(&mut self.deferred_history_lines);
            tui.insert_history_hyperlink_lines_with_wrap_policy(
                lines,
                self.history_line_wrap_policy(),
            );
        }
        self.overlay = None;
        self.backtrack.overlay_preview_active = false;
        if was_backtrack {
            // Ensure backtrack state is fully reset when overlay closes (e.g. via 'q').
            self.reset_backtrack_state();
        }
    }

    /// Rebuild the terminal scrollback from the current transcript cells.
    ///
    /// A rollback removes future cells from `transcript_cells`, but the terminal's physical
    /// scrollback still contains the old rendered rows. Clear it first so rewind behaves like a
    /// real history cut instead of appending the trimmed transcript below stale future turns.
    pub(crate) fn render_transcript_once(&mut self, tui: &mut tui::Tui) -> Result<()> {
        tui.clear_pending_history_lines();
        if tui.is_alt_screen_active() {
            tui.terminal.clear_visible_screen()?;
        } else {
            tui.terminal.clear_scrollback_and_visible_screen_ansi()?;
        }

        let mut area = tui.terminal.viewport_area;
        if area.y > 0 {
            area.y = 0;
            tui.terminal.set_viewport_area(area);
        }

        let width = tui.terminal.last_known_screen_size.width;
        let reflowed_lines = self
            .render_transcript_lines_for_main_view_refresh(width)
            .lines;
        self.deferred_history_lines.clear();
        if !reflowed_lines.is_empty() {
            tui.insert_history_hyperlink_lines_with_wrap_policy(
                reflowed_lines,
                self.history_line_wrap_policy(),
            );
        }
        Ok(())
    }

    /// Initialize backtrack state and show composer hint.
    fn prime_backtrack(&mut self) {
        self.backtrack.primed = true;
        self.backtrack.nth_user_message = usize::MAX;
        self.backtrack.base_id = self.chat_widget.thread_id();
        if has_backtrack_target(&self.transcript_cells) {
            self.chat_widget.show_esc_backtrack_hint();
        }
    }

    /// Open overlay and begin backtrack preview flow (first step + highlight).
    fn open_backtrack_preview(&mut self, tui: &mut tui::Tui) {
        if !has_backtrack_target(&self.transcript_cells) {
            self.reset_backtrack_state();
            self.chat_widget
                .add_info_message(NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(), /*hint*/ None);
            tui.frame_requester().schedule_frame();
            return;
        }

        self.open_transcript_overlay(tui);
        self.backtrack.overlay_preview_active = true;
        // Composer is hidden by overlay; clear its hint.
        self.chat_widget.clear_esc_backtrack_hint();
        self.step_backtrack_and_highlight(tui);
    }

    /// When overlay is already open, begin preview mode and select latest rewind target.
    fn begin_overlay_backtrack_preview(&mut self, tui: &mut tui::Tui) {
        if !has_backtrack_target(&self.transcript_cells) {
            self.close_transcript_overlay(tui);
            self.chat_widget
                .add_info_message(NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(), /*hint*/ None);
            tui.frame_requester().schedule_frame();
            return;
        }

        self.backtrack.primed = true;
        self.backtrack.base_id = self.chat_widget.thread_id();
        self.backtrack.overlay_preview_active = true;
        let count = rewind_target_count(&self.transcript_cells);
        if let Some(last) = count.checked_sub(1) {
            self.apply_backtrack_selection_internal(last);
        }
        tui.frame_requester().schedule_frame();
    }

    /// Step selection to the next older rewind target and update overlay.
    fn step_backtrack_and_highlight(&mut self, tui: &mut tui::Tui) {
        let count = rewind_target_count(&self.transcript_cells);
        if count == 0 {
            return;
        }

        let last_index = count.saturating_sub(1);
        let next_selection = if self.backtrack.nth_user_message == usize::MAX {
            last_index
        } else if self.backtrack.nth_user_message == 0 {
            0
        } else {
            self.backtrack
                .nth_user_message
                .saturating_sub(1)
                .min(last_index)
        };

        self.apply_backtrack_selection_internal(next_selection);
        tui.frame_requester().schedule_frame();
    }

    /// Step selection to the next newer rewind target and update overlay.
    fn step_forward_backtrack_and_highlight(&mut self, tui: &mut tui::Tui) {
        let count = rewind_target_count(&self.transcript_cells);
        if count == 0 {
            return;
        }

        let last_index = count.saturating_sub(1);
        let next_selection = if self.backtrack.nth_user_message == usize::MAX {
            last_index
        } else {
            self.backtrack
                .nth_user_message
                .saturating_add(1)
                .min(last_index)
        };

        self.apply_backtrack_selection_internal(next_selection);
        tui.frame_requester().schedule_frame();
    }

    /// Apply a computed backtrack selection to the overlay and internal counter.
    fn apply_backtrack_selection_internal(&mut self, nth_user_message: usize) {
        if let Some(cell_idx) = nth_rewind_target_position(&self.transcript_cells, nth_user_message)
        {
            self.backtrack.nth_user_message = nth_user_message;
            if let Some(Overlay::Transcript(t)) = &mut self.overlay {
                t.set_highlight_cell(Some(cell_idx));
            }
        } else {
            self.backtrack.nth_user_message = usize::MAX;
            if let Some(Overlay::Transcript(t)) = &mut self.overlay {
                t.set_highlight_cell(/*cell*/ None);
            }
        }
    }

    /// Forwards an event to the overlay and closes it if done.
    ///
    /// The transcript overlay draw path is special because the overlay should match the main
    /// viewport while the active cell is still streaming or mutating.
    ///
    /// `TranscriptOverlay` owns committed transcript cells, while `ChatWidget` owns the current
    /// in-flight active cell (often a coalesced exec/tool group). During draws we append that
    /// in-flight cell as a cached, render-only live tail so `Ctrl+T` does not appear to "lose" tool
    /// calls until a later flush boundary.
    ///
    /// This logic lives here (instead of inside the overlay widget) because `ChatWidget` is the
    /// source of truth for the active cell and its cache invalidation key, and because `App` owns
    /// overlay lifecycle and frame scheduling for animations.
    fn overlay_forward_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        if matches!(&event, TuiEvent::Draw | TuiEvent::Resize)
            && let Some(Overlay::Transcript(t)) = &mut self.overlay
        {
            let active_key = self.chat_widget.active_cell_transcript_key();
            let chat_widget = &self.chat_widget;
            tui.draw(u16::MAX, |frame| {
                let width = frame.area().width.max(1);
                t.sync_live_tail(width, active_key, |w| {
                    chat_widget.active_cell_transcript_hyperlink_lines(w)
                });
                t.render(frame.area(), frame.buffer);
            })?;
            let close_overlay = t.is_done();
            if !close_overlay
                && active_key.is_some_and(|key| key.animation_tick.is_some())
                && t.is_scrolled_to_bottom()
            {
                tui.frame_requester()
                    .schedule_frame_in(std::time::Duration::from_millis(50));
            }
            if close_overlay {
                self.close_transcript_overlay(tui);
                tui.frame_requester().schedule_frame();
            }
            return Ok(());
        }

        if let Some(overlay) = &mut self.overlay {
            overlay.handle_event(tui, event)?;
            if overlay.is_done() {
                self.close_transcript_overlay(tui);
                tui.frame_requester().schedule_frame();
            }
        }
        Ok(())
    }

    /// Handle Enter in overlay backtrack preview: confirm selection and reset state.
    fn overlay_confirm_backtrack(&mut self, tui: &mut tui::Tui) {
        let nth_user_message = self.backtrack.nth_user_message;
        let selection = self.backtrack_selection(nth_user_message);
        self.close_transcript_overlay(tui);
        if let Some(selection) = selection {
            self.apply_backtrack_rollback(selection);
            tui.frame_requester().schedule_frame();
        }
    }

    /// Handle Esc in overlay backtrack preview: step selection if armed, else forward.
    fn overlay_step_backtrack(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        if self.backtrack.base_id.is_some() {
            self.step_backtrack_and_highlight(tui);
        } else {
            self.overlay_forward_event(tui, event)?;
        }
        Ok(())
    }

    /// Handle Right in overlay backtrack preview: step selection forward if armed, else forward.
    fn overlay_step_backtrack_forward(
        &mut self,
        tui: &mut tui::Tui,
        event: TuiEvent,
    ) -> Result<()> {
        if self.backtrack.base_id.is_some() {
            self.step_forward_backtrack_and_highlight(tui);
        } else {
            self.overlay_forward_event(tui, event)?;
        }
        Ok(())
    }

    /// Confirm a primed backtrack from the main view (no overlay visible).
    /// Computes the prefill from the selected rewind target for rollback.
    pub(crate) fn confirm_backtrack_from_main(&mut self) -> Option<BacktrackSelection> {
        let selection = self.backtrack_selection(self.backtrack.nth_user_message);
        self.reset_backtrack_state();
        selection
    }

    /// Clear all backtrack-related state and composer hints.
    pub(crate) fn reset_backtrack_state(&mut self) {
        self.backtrack.primed = false;
        self.backtrack.base_id = None;
        self.backtrack.nth_user_message = usize::MAX;
        // In case a hint is somehow still visible (e.g., race with overlay open/close).
        self.chat_widget.clear_esc_backtrack_hint();
    }

    pub(crate) fn apply_backtrack_selection(
        &mut self,
        tui: &mut tui::Tui,
        selection: BacktrackSelection,
    ) {
        self.apply_backtrack_rollback(selection);
        tui.frame_requester().schedule_frame();
    }

    pub(crate) fn handle_backtrack_rollback_succeeded(&mut self, num_turns: u32) {
        if self.backtrack.pending_rollback.is_some() {
            self.finish_pending_backtrack();
        } else {
            self.app_event_tx
                .send(AppEvent::ApplyThreadRollback { num_turns });
        }
    }

    pub(crate) fn handle_backtrack_rollback_failed(&mut self) {
        self.backtrack.pending_rollback = None;
    }

    /// Apply rollback semantics for a confirmed rollback where this TUI does
    /// not have an in-flight backtrack request (`pending_rollback` is `None`).
    ///
    /// Returns `true` when local transcript state changed.
    pub(crate) fn apply_non_pending_thread_rollback(&mut self, num_turns: u32) -> bool {
        if !trim_transcript_cells_drop_last_n_user_turns(&mut self.transcript_cells, num_turns) {
            return false;
        }
        self.chat_widget
            .truncate_agent_copy_history_to_user_turn_count(user_count(&self.transcript_cells));
        self.sync_overlay_after_transcript_trim();
        self.backtrack_render_pending = true;
        true
    }

    /// Finish a pending rollback by applying the local trim and scheduling a scrollback refresh.
    ///
    /// We ignore events that do not correspond to the currently active thread to avoid applying
    /// stale updates after a session switch.
    fn finish_pending_backtrack(&mut self) {
        let Some(pending) = self.backtrack.pending_rollback.take() else {
            return;
        };
        if pending.thread_id != self.chat_widget.thread_id() {
            // Ignore rollbacks targeting a prior thread.
            return;
        }
        if trim_transcript_cells_to_nth_user(
            &mut self.transcript_cells,
            pending.selection.nth_user_message,
        ) {
            self.chat_widget
                .truncate_agent_copy_history_to_user_turn_count(user_count(&self.transcript_cells));
            self.sync_overlay_after_transcript_trim();
            self.backtrack_render_pending = true;
        }
    }

    fn backtrack_selection(&self, nth_user_message: usize) -> Option<BacktrackSelection> {
        if !self.rewind_target_is_current(nth_user_message) {
            return None;
        }

        let (prefill, text_elements, local_image_paths, remote_image_urls) =
            nth_rewind_target_position(&self.transcript_cells, nth_user_message)
                .and_then(|idx| self.transcript_cells.get(idx))
                .and_then(rewind_target_selection_payload)?;

        Some(BacktrackSelection {
            nth_user_message,
            prefill,
            text_elements,
            local_image_paths,
            remote_image_urls,
        })
    }

    fn rewind_target_is_current(&self, nth_user_message: usize) -> bool {
        let Some(base_id) = self.backtrack.base_id else {
            return false;
        };
        self.chat_widget.thread_id() == Some(base_id)
            && nth_rewind_target_position(&self.transcript_cells, nth_user_message).is_some()
    }

    fn rewind_points(&self) -> Vec<RewindPoint> {
        rewind_points_from_cells(&self.transcript_cells)
    }

    fn restore_code_to_rewind_point(
        &self,
        nth_user_message: usize,
    ) -> std::result::Result<(), String> {
        let points = self.rewind_points();
        let cwd = &self.chat_widget.config_ref().cwd;
        let snapshots = points
            .iter()
            .find(|point| point.nth_user_message == nth_user_message)
            .map(|point| point.file_snapshots.clone())
            .unwrap_or_default();

        if snapshots.is_empty() {
            return Err(
                "No restorable code snapshots were recorded for that rewind point.".to_string(),
            );
        }

        crate::rewind_restore::restore_code_to_snapshots(cwd, &snapshots)
    }

    /// Keep transcript-related UI state aligned after `transcript_cells` was trimmed.
    ///
    /// This does three things:
    /// 1. If transcript overlay is open, replace its committed cells so removed turns disappear.
    /// 2. If backtrack preview is active, clamp/recompute the highlighted user selection.
    /// 3. Drop deferred transcript lines buffered while overlay was open to avoid flushing lines
    ///    for cells that were just removed by the trim.
    fn sync_overlay_after_transcript_trim(&mut self) {
        if let Some(Overlay::Transcript(t)) = &mut self.overlay {
            t.replace_cells(self.transcript_cells.clone());
        }
        if self.backtrack.overlay_preview_active {
            let total_targets = rewind_target_count(&self.transcript_cells);
            let next_selection = if total_targets == 0 {
                usize::MAX
            } else {
                self.backtrack
                    .nth_user_message
                    .min(total_targets.saturating_sub(1))
            };
            self.apply_backtrack_selection_internal(next_selection);
        }
        // While overlay is open, we buffer rendered history lines and flush them on close.
        // If rollback trimmed cells meanwhile, those buffered lines can reference removed turns.
        self.deferred_history_lines.clear();
    }
}

fn rewind_points_from_cells(transcript_cells: &[Arc<dyn HistoryCell>]) -> Vec<RewindPoint> {
    let rewind_positions: Vec<usize> = rewind_target_positions_iter(transcript_cells).collect();
    let mut turn_changes = Vec::with_capacity(rewind_positions.len());

    for (nth_user_message, target_idx) in rewind_positions.iter().copied().enumerate() {
        let next_target_idx = rewind_positions
            .get(nth_user_message + 1)
            .copied()
            .unwrap_or(transcript_cells.len());
        let prompt = transcript_cells
            .get(target_idx)
            .and_then(rewind_target_prompt)
            .unwrap_or_default();
        let target_restores_code = transcript_cells
            .get(target_idx)
            .is_some_and(|cell| !is_user_shell_rewind_target(cell));

        let mut latest_turn_diff = None;
        let mut latest_patch_stats = None;

        if target_restores_code {
            for cell in &transcript_cells[target_idx + 1..next_target_idx] {
                if let Some(turn_diff) = cell.as_any().downcast_ref::<TurnDiffHistoryCell>() {
                    let diff = turn_diff.unified_diff().trim();
                    if !diff.is_empty() || !turn_diff.file_snapshots().is_empty() {
                        latest_turn_diff =
                            Some((diff.to_string(), turn_diff.file_snapshots().to_vec()));
                    }
                    continue;
                }
                if let Some(patch) = cell.as_any().downcast_ref::<PatchHistoryCell>() {
                    latest_patch_stats = Some(stats_from_file_changes(patch.changes()));
                }
            }
        }

        let turn_code_change = if let Some((diff, file_snapshots)) = latest_turn_diff {
            let stats = if file_snapshots.is_empty() {
                stats_from_unified_diff(&diff)
            } else {
                stats_from_file_snapshots(&file_snapshots, &diff)
            };
            RewindTurnCodeChange {
                stats,
                unified_diff: diff,
                file_snapshots,
            }
        } else {
            RewindTurnCodeChange {
                stats: latest_patch_stats.unwrap_or_default(),
                ..Default::default()
            }
        };

        turn_changes.push((nth_user_message, prompt, turn_code_change));
    }

    turn_changes
        .iter()
        .enumerate()
        .map(|(idx, (nth_user_message, prompt, _))| {
            let mut unified_diff = String::new();
            let mut file_snapshots = Vec::new();
            for (_, _, turn_code_change) in turn_changes[idx..].iter().rev() {
                if !turn_code_change.unified_diff.trim().is_empty() {
                    unified_diff.push_str(&turn_code_change.unified_diff);
                    unified_diff.push('\n');
                }
                file_snapshots.extend(turn_code_change.file_snapshots.iter().cloned().rev());
            }

            let stats = if file_snapshots.is_empty() {
                aggregate_code_change_stats(
                    turn_changes[idx..]
                        .iter()
                        .map(|(_, _, turn_code_change)| &turn_code_change.stats),
                )
            } else {
                stats_from_file_snapshots(&file_snapshots, &unified_diff)
            };

            RewindPoint {
                nth_user_message: *nth_user_message,
                prompt: prompt.clone(),
                stats,
                file_snapshots,
            }
        })
        .collect()
}

fn trim_transcript_cells_to_nth_user(
    transcript_cells: &mut Vec<Arc<dyn HistoryCell>>,
    nth_user_message: usize,
) -> bool {
    if nth_user_message == usize::MAX {
        return false;
    }

    if let Some(cut_idx) = nth_rewind_target_position(transcript_cells, nth_user_message) {
        let original_len = transcript_cells.len();
        transcript_cells.truncate(cut_idx);
        return transcript_cells.len() != original_len;
    }
    false
}

fn rewind_prompt_label(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or("").trim();
    let label = if first_line.is_empty() {
        "(empty message)"
    } else {
        first_line
    };
    const MAX_CHARS: usize = 96;
    if label.chars().count() <= MAX_CHARS {
        return label.to_string();
    }
    let mut truncated = label
        .chars()
        .take(MAX_CHARS.saturating_sub(1))
        .collect::<String>();
    truncated.push('…');
    truncated
}

fn stats_from_unified_diff(diff: &str) -> CodeChangeStats {
    let mut stats = CodeChangeStats::default();
    let mut paths = Vec::new();
    let mut saw_file_header = false;

    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            stats.files += 1;
            saw_file_header = true;
            continue;
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            if path != "/dev/null" {
                paths.push(clean_diff_path(path));
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("--- ") {
            if path != "/dev/null" && paths.is_empty() {
                paths.push(clean_diff_path(path));
            }
            continue;
        }
        if line.starts_with('+') {
            stats.added += 1;
        } else if line.starts_with('-') {
            stats.removed += 1;
        }
    }

    if !saw_file_header && (stats.added > 0 || stats.removed > 0) {
        stats.files = 1;
    }
    paths.dedup();
    if paths.len() == 1 {
        stats.single_path = paths.pop();
    }
    stats
}

fn stats_from_file_snapshots(snapshots: &[TurnDiffFileSnapshot], diff: &str) -> CodeChangeStats {
    let mut stats = stats_from_unified_diff(diff);
    stats.files = snapshots
        .iter()
        .filter(|snapshot| snapshot.before != snapshot.after)
        .count();

    let mut paths = Vec::new();
    for snapshot in snapshots {
        if snapshot.before == snapshot.after {
            continue;
        }
        let path = if snapshot.after.is_some() {
            &snapshot.after_path
        } else {
            &snapshot.before_path
        };
        if !paths.iter().any(|existing| existing == path) {
            paths.push(path.clone());
        }
    }
    if paths.len() == 1 {
        stats.single_path = paths.pop();
    } else {
        stats.single_path = None;
    }
    stats
}

fn stats_from_file_changes(changes: &HashMap<PathBuf, FileChange>) -> CodeChangeStats {
    let mut stats = CodeChangeStats {
        files: changes.len(),
        ..Default::default()
    };
    let mut paths = Vec::new();

    for (path, change) in changes {
        paths.push(path.clone());
        match change {
            FileChange::Add { content } => {
                stats.added += content_line_count(content);
            }
            FileChange::Delete { content } => {
                stats.removed += content_line_count(content);
            }
            FileChange::Update {
                unified_diff,
                move_path,
            } => {
                if let Some(move_path) = move_path {
                    paths.push(move_path.clone());
                }
                let diff_stats = stats_from_unified_diff(unified_diff);
                stats.added += diff_stats.added;
                stats.removed += diff_stats.removed;
            }
        }
    }

    paths.sort();
    paths.dedup();
    if paths.len() == 1 {
        stats.single_path = paths.pop();
    }
    stats
}

fn aggregate_code_change_stats<'a>(
    stats_iter: impl Iterator<Item = &'a CodeChangeStats>,
) -> CodeChangeStats {
    let mut aggregate = CodeChangeStats::default();
    let mut single_path = None::<PathBuf>;
    let mut has_multiple_paths = false;

    for stats in stats_iter {
        aggregate.files += stats.files;
        aggregate.added += stats.added;
        aggregate.removed += stats.removed;

        if !stats.has_changes() {
            continue;
        }

        match (&single_path, &stats.single_path) {
            (None, Some(path)) if !has_multiple_paths => {
                single_path = Some(path.clone());
            }
            (Some(existing), Some(path)) if existing == path => {}
            _ => {
                has_multiple_paths = true;
                single_path = None;
            }
        }
    }

    if !has_multiple_paths {
        aggregate.single_path = single_path;
    }
    aggregate
}

fn content_line_count(content: &str) -> usize {
    if content.is_empty() {
        0
    } else {
        content.lines().count().max(1)
    }
}

fn clean_diff_path(path: &str) -> PathBuf {
    let path = path
        .trim()
        .strip_prefix("a/")
        .or_else(|| path.trim().strip_prefix("b/"))
        .unwrap_or_else(|| path.trim());
    PathBuf::from(path)
}

pub(crate) fn trim_transcript_cells_drop_last_n_user_turns(
    transcript_cells: &mut Vec<Arc<dyn HistoryCell>>,
    num_turns: u32,
) -> bool {
    if num_turns == 0 {
        return false;
    }

    let target_positions: Vec<usize> = rewind_target_positions_iter(transcript_cells).collect();
    let Some(&first_target_idx) = target_positions.first() else {
        return false;
    };

    let turns_from_end = usize::try_from(num_turns).unwrap_or(usize::MAX);
    let cut_idx = if turns_from_end >= target_positions.len() {
        first_target_idx
    } else {
        target_positions[target_positions.len() - turns_from_end]
    };
    let original_len = transcript_cells.len();
    transcript_cells.truncate(cut_idx);
    transcript_cells.len() != original_len
}

pub(crate) fn user_count(cells: &[Arc<dyn HistoryCell>]) -> usize {
    user_positions_iter(cells).count()
}

fn rewind_target_count(cells: &[Arc<dyn HistoryCell>]) -> usize {
    rewind_target_positions_iter(cells).count()
}

fn has_backtrack_target(cells: &[Arc<dyn HistoryCell>]) -> bool {
    rewind_target_count(cells) > 0
}

fn nth_rewind_target_position(cells: &[Arc<dyn HistoryCell>], nth: usize) -> Option<usize> {
    rewind_target_positions_iter(cells)
        .enumerate()
        .find_map(|(i, idx)| (i == nth).then_some(idx))
}

fn rewind_target_positions_iter(
    cells: &[Arc<dyn HistoryCell>],
) -> impl Iterator<Item = usize> + '_ {
    let session_start_type = TypeId::of::<SessionInfoCell>();
    let type_of = |cell: &Arc<dyn HistoryCell>| cell.as_any().type_id();

    let start = cells
        .iter()
        .rposition(|cell| type_of(cell) == session_start_type)
        .map_or(0, |idx| idx + 1);

    cells
        .iter()
        .enumerate()
        .skip(start)
        .filter_map(move |(idx, cell)| rewind_target_prompt(cell).map(|_| idx))
}

fn user_positions_iter(cells: &[Arc<dyn HistoryCell>]) -> impl Iterator<Item = usize> + '_ {
    let session_start_type = TypeId::of::<SessionInfoCell>();
    let user_type = TypeId::of::<UserHistoryCell>();
    let type_of = |cell: &Arc<dyn HistoryCell>| cell.as_any().type_id();

    let start = cells
        .iter()
        .rposition(|cell| type_of(cell) == session_start_type)
        .map_or(0, |idx| idx + 1);

    cells
        .iter()
        .enumerate()
        .skip(start)
        .filter_map(move |(idx, cell)| (type_of(cell) == user_type).then_some(idx))
}

fn rewind_target_prompt(cell: &Arc<dyn HistoryCell>) -> Option<String> {
    if let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>() {
        return Some(cell.message.clone());
    }

    cell.as_any()
        .downcast_ref::<ExecCell>()
        .and_then(user_shell_prefill)
}

fn is_user_shell_rewind_target(cell: &Arc<dyn HistoryCell>) -> bool {
    cell.as_any()
        .downcast_ref::<ExecCell>()
        .and_then(user_shell_prefill)
        .is_some()
}

fn rewind_target_selection_payload(
    cell: &Arc<dyn HistoryCell>,
) -> Option<(String, Vec<TextElement>, Vec<PathBuf>, Vec<String>)> {
    if let Some(cell) = cell.as_any().downcast_ref::<UserHistoryCell>() {
        return Some((
            cell.message.clone(),
            cell.text_elements.clone(),
            cell.local_image_paths.clone(),
            cell.remote_image_urls.clone(),
        ));
    }

    cell.as_any()
        .downcast_ref::<ExecCell>()
        .and_then(user_shell_prefill)
        .map(|prefill| (prefill, Vec::new(), Vec::new(), Vec::new()))
}

fn user_shell_prefill(cell: &ExecCell) -> Option<String> {
    cell.iter_calls()
        .find(|call| call.is_user_shell_command())
        .map(|call| strip_bash_lc_and_escape(&call.command).trim().to_string())
        .filter(|command| !command.is_empty())
        .map(|command| format!("!{command}"))
}

#[cfg(test)]
fn agent_group_count(cells: &[Arc<dyn crate::history_cell::HistoryCell>]) -> usize {
    agent_group_positions_iter(cells).count()
}

#[cfg(test)]
fn agent_group_positions_iter(
    cells: &[Arc<dyn crate::history_cell::HistoryCell>],
) -> impl Iterator<Item = usize> + '_ {
    let session_start_type = TypeId::of::<SessionInfoCell>();
    let type_of = |cell: &Arc<dyn crate::history_cell::HistoryCell>| cell.as_any().type_id();

    let start = cells
        .iter()
        .rposition(|cell| type_of(cell) == session_start_type)
        .map_or(0, |idx| idx + 1);

    cells
        .iter()
        .enumerate()
        .skip(start)
        .filter_map(move |(idx, cell)| {
            let is_agent = cell.as_any().downcast_ref::<AgentMessageCell>().is_some();
            let is_copy_source_group = is_agent && !cell.is_stream_continuation();
            is_copy_source_group.then_some(idx)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_cell::ExecCall;
    use crate::exec_cell::ExecCell;
    use crate::history_cell::AgentMessageCell;
    use crate::history_cell::HistoryCell;
    use crate::rewind_restore::apply_file_snapshot;
    use crate::rewind_restore::restore_code_to_snapshots;
    use codex_protocol::protocol::ExecCommandSource;
    use codex_protocol::protocol::TurnDiffFileContent;
    use codex_protocol::protocol::TurnDiffFileMode;
    use pretty_assertions::assert_eq;
    use ratatui::prelude::Line;
    use std::fs;
    use std::process::Command;
    use std::sync::Arc;

    fn render_lines(lines: &[Line<'static>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    fn user_shell_cell(command: &[&str]) -> Arc<dyn HistoryCell> {
        Arc::new(ExecCell::new(
            ExecCall {
                call_id: "user-shell".to_string(),
                command: command.iter().map(|part| (*part).to_string()).collect(),
                parsed: Vec::new(),
                output: None,
                source: ExecCommandSource::UserShell.into(),
                start_time: None,
                duration: None,
                interaction_input: None,
            },
            /*animations_enabled*/ false,
        )) as Arc<dyn HistoryCell>
    }

    fn regular_content(bytes: &[u8]) -> TurnDiffFileContent {
        TurnDiffFileContent {
            bytes: bytes.to_vec(),
            mode: TurnDiffFileMode::Regular,
        }
    }

    fn snapshot(path: &str, before: Option<&[u8]>, after: Option<&[u8]>) -> TurnDiffFileSnapshot {
        TurnDiffFileSnapshot {
            before_path: PathBuf::from(path),
            after_path: PathBuf::from(path),
            before: before.map(regular_content),
            after: after.map(regular_content),
        }
    }

    #[test]
    fn trim_transcript_for_first_user_drops_user_and_newer_cells() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(UserHistoryCell {
                message: "first user".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("assistant")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
        ];
        trim_transcript_cells_to_nth_user(&mut cells, /*nth_user_message*/ 0);

        assert!(cells.is_empty());
    }

    #[test]
    fn trim_transcript_preserves_cells_before_selected_user() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("intro")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];
        trim_transcript_cells_to_nth_user(&mut cells, /*nth_user_message*/ 0);

        assert_eq!(cells.len(), 1);
        let agent = cells[0]
            .as_any()
            .downcast_ref::<AgentMessageCell>()
            .expect("agent cell");
        let agent_lines = agent.display_lines(u16::MAX);
        assert_eq!(agent_lines.len(), 1);
        let intro_text: String = agent_lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(intro_text, "• intro");
    }

    #[test]
    fn trim_transcript_for_later_user_keeps_prior_history() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("intro")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("between")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "second".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("tail")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];
        trim_transcript_cells_to_nth_user(&mut cells, /*nth_user_message*/ 1);

        assert_eq!(cells.len(), 3);
        let agent_intro = cells[0]
            .as_any()
            .downcast_ref::<AgentMessageCell>()
            .expect("intro agent");
        let intro_lines = agent_intro.display_lines(u16::MAX);
        let intro_text: String = intro_lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(intro_text, "• intro");

        let user_first = cells[1]
            .as_any()
            .downcast_ref::<UserHistoryCell>()
            .expect("first user");
        assert_eq!(user_first.message, "first");

        let agent_between = cells[2]
            .as_any()
            .downcast_ref::<AgentMessageCell>()
            .expect("between agent");
        let between_lines = agent_between.display_lines(u16::MAX);
        let between_text: String = between_lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(between_text, "  between");
    }

    #[test]
    fn trim_transcript_for_shell_command_drops_shell_and_newer_cells() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after first")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
            user_shell_cell(&["bash", "-lc", "ls"]),
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after shell")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];

        trim_transcript_cells_to_nth_user(&mut cells, /*nth_user_message*/ 1);

        assert_eq!(cells.len(), 2);
        let first_user = cells[0]
            .as_any()
            .downcast_ref::<UserHistoryCell>()
            .expect("first user");
        assert_eq!(first_user.message, "first");
    }

    #[test]
    fn rewind_points_restore_code_to_before_selected_message() {
        let first_turn_snapshots = vec![
            snapshot("app.txt", None, Some(b"v1")),
            snapshot("keep.txt", None, Some(b"keep")),
            snapshot("delete-me.txt", None, Some(b"delete")),
        ];
        let second_turn_snapshots = vec![
            snapshot("app.txt", Some(b"v1"), Some(b"v2")),
            snapshot("delete-me.txt", Some(b"delete"), None),
            snapshot("keep.txt", Some(b"keep"), Some(b"keep")),
            snapshot("new.txt", None, Some(b"new")),
        ];
        let cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(UserHistoryCell {
                message: "create files".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(crate::history_cell::new_turn_diff_event(
                String::new(),
                first_turn_snapshots,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "change files".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(crate::history_cell::new_turn_diff_event(
                String::new(),
                second_turn_snapshots,
            )) as Arc<dyn HistoryCell>,
        ];

        let points = rewind_points_from_cells(&cells);

        assert_eq!(points.len(), 2);
        assert_eq!(points[0].file_snapshots.len(), 7);
        assert_eq!(points[1].file_snapshots.len(), 4);

        let first_dir = tempfile::tempdir().expect("first tempdir");
        fs::write(first_dir.path().join("app.txt"), b"v2").expect("write app");
        fs::write(first_dir.path().join("keep.txt"), b"keep").expect("write keep");
        fs::write(first_dir.path().join("new.txt"), b"new").expect("write new");
        restore_code_to_snapshots(first_dir.path(), &points[0].file_snapshots)
            .expect("restore to before first selected message");

        assert!(!first_dir.path().join("app.txt").exists());
        assert!(!first_dir.path().join("keep.txt").exists());
        assert!(!first_dir.path().join("delete-me.txt").exists());
        assert!(!first_dir.path().join("new.txt").exists());

        let second_dir = tempfile::tempdir().expect("second tempdir");
        fs::write(second_dir.path().join("app.txt"), b"v2").expect("write app");
        fs::write(second_dir.path().join("keep.txt"), b"manual").expect("write keep");
        fs::write(second_dir.path().join("new.txt"), b"new").expect("write new");
        restore_code_to_snapshots(second_dir.path(), &points[1].file_snapshots)
            .expect("restore to before second selected message");

        assert_eq!(
            fs::read(second_dir.path().join("app.txt")).expect("read app"),
            b"v1"
        );
        assert_eq!(
            fs::read(second_dir.path().join("keep.txt")).expect("read keep"),
            b"keep"
        );
        assert_eq!(
            fs::read(second_dir.path().join("delete-me.txt")).expect("read delete-me"),
            b"delete"
        );
        assert!(!second_dir.path().join("new.txt").exists());
    }

    #[test]
    fn trim_drop_last_n_user_turns_applies_rollback_semantics() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after first")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "second".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after second")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];

        let changed =
            trim_transcript_cells_drop_last_n_user_turns(&mut cells, /*num_turns*/ 1);

        assert!(changed);
        assert_eq!(cells.len(), 2);
        let first_user = cells[0]
            .as_any()
            .downcast_ref::<UserHistoryCell>()
            .expect("first user");
        assert_eq!(first_user.message, "first");
    }

    #[test]
    fn trim_drop_last_n_user_turns_counts_shell_commands() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            user_shell_cell(&["zsh", "-lc", "pwd && ls"]),
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after shell")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];

        let changed =
            trim_transcript_cells_drop_last_n_user_turns(&mut cells, /*num_turns*/ 1);

        assert!(changed);
        assert_eq!(cells.len(), 1);
        let first_user = cells[0]
            .as_any()
            .downcast_ref::<UserHistoryCell>()
            .expect("first user");
        assert_eq!(first_user.message, "first");
    }

    #[test]
    fn trim_drop_last_n_user_turns_allows_overflow() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("intro")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(UserHistoryCell {
                message: "first".to_string(),
                text_elements: Vec::new(),
                local_image_paths: Vec::new(),
                remote_image_urls: Vec::new(),
            }) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("after")],
                /*is_first_line*/ false,
            )) as Arc<dyn HistoryCell>,
        ];

        let changed = trim_transcript_cells_drop_last_n_user_turns(&mut cells, u32::MAX);

        assert!(changed);
        assert_eq!(cells.len(), 1);
        let intro = cells[0]
            .as_any()
            .downcast_ref::<AgentMessageCell>()
            .expect("intro agent");
        let intro_lines = intro.display_lines(u16::MAX);
        let intro_text: String = intro_lines[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(intro_text, "• intro");
    }

    #[test]
    fn agent_group_count_ignores_context_compacted_marker() {
        let cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("first")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(crate::history_cell::new_info_event(
                "Context compacted".to_string(),
                /*hint*/ None,
            )) as Arc<dyn HistoryCell>,
            Arc::new(AgentMessageCell::new(
                vec![Line::from("second")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
        ];

        assert_eq!(agent_group_count(&cells), 2);
    }

    #[test]
    fn backtrack_target_accepts_user_message_or_shell_command() {
        let mut cells: Vec<Arc<dyn HistoryCell>> = vec![
            Arc::new(AgentMessageCell::new(
                vec![Line::from("assistant")],
                /*is_first_line*/ true,
            )) as Arc<dyn HistoryCell>,
            Arc::new(crate::history_cell::new_info_event(
                "Context compacted".to_string(),
                /*hint*/ None,
            )) as Arc<dyn HistoryCell>,
        ];

        assert!(!has_backtrack_target(&cells));

        cells.push(user_shell_cell(&["bash", "-lc", "ls"]));
        assert!(has_backtrack_target(&cells));
        assert_eq!(rewind_target_prompt(&cells[2]), Some("!ls".to_string()));

        cells.clear();
        cells.push(Arc::new(UserHistoryCell {
            message: "hello".to_string(),
            text_elements: Vec::new(),
            local_image_paths: Vec::new(),
            remote_image_urls: Vec::new(),
        }) as Arc<dyn HistoryCell>);

        assert!(has_backtrack_target(&cells));
    }

    #[test]
    fn stats_from_file_changes_counts_added_and_deleted_files() {
        let mut changes = HashMap::new();
        changes.insert(
            PathBuf::from("hi.txt"),
            FileChange::Delete {
                content: "hi\n".to_string(),
            },
        );
        changes.insert(
            PathBuf::from("hi2.txt"),
            FileChange::Add {
                content: "hi2\n".to_string(),
            },
        );

        let stats = stats_from_file_changes(&changes);

        assert_eq!(stats.files, 2);
        assert_eq!(stats.added, 1);
        assert_eq!(stats.removed, 1);
        assert_eq!(stats.single_path, None);
    }

    #[test]
    fn backtrack_unavailable_info_message_snapshot() {
        let cell = crate::history_cell::new_info_event(
            NO_PREVIOUS_MESSAGE_TO_EDIT.to_string(),
            /*hint*/ None,
        );
        let rendered = render_lines(&cell.display_lines(/*width*/ 80)).join("\n");

        insta::assert_snapshot!(rendered);
    }

    #[test]
    fn apply_file_snapshot_restores_rename_from_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hi = dir.path().join("hi.txt");
        let hi2 = dir.path().join("hi2.txt");
        fs::write(&hi2, b"hi2").expect("write hi2");

        let snapshot = TurnDiffFileSnapshot {
            before_path: PathBuf::from("hi.txt"),
            after_path: PathBuf::from("hi2.txt"),
            before: Some(TurnDiffFileContent {
                bytes: b"hi".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
            after: Some(TurnDiffFileContent {
                bytes: b"hi2".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
        };

        apply_file_snapshot(dir.path(), &snapshot).expect("apply snapshot");

        assert_eq!(fs::read(&hi).expect("read hi"), b"hi");
        assert!(!hi2.exists());
    }

    #[test]
    fn apply_file_snapshot_removes_added_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let added = dir.path().join("added.txt");
        fs::write(&added, b"new").expect("write added");

        let snapshot = TurnDiffFileSnapshot {
            before_path: PathBuf::from("added.txt"),
            after_path: PathBuf::from("added.txt"),
            before: None,
            after: Some(TurnDiffFileContent {
                bytes: b"new".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
        };

        apply_file_snapshot(dir.path(), &snapshot).expect("apply snapshot");

        assert!(!added.exists());
    }

    #[test]
    fn restore_code_to_snapshots_overwrites_later_manual_edits_to_tracked_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("tracked.txt");
        fs::write(&file, b"manual edit").expect("write manual");

        let snapshot = TurnDiffFileSnapshot {
            before_path: PathBuf::from("tracked.txt"),
            after_path: PathBuf::from("tracked.txt"),
            before: Some(TurnDiffFileContent {
                bytes: b"before".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
            after: Some(TurnDiffFileContent {
                bytes: b"after".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
        };

        restore_code_to_snapshots(dir.path(), &[snapshot]).expect("restore snapshot");

        assert_eq!(fs::read(&file).expect("read current"), b"before");
    }

    #[test]
    fn restore_code_to_snapshots_overwrites_occupied_rename_destination() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hi = dir.path().join("hi.txt");
        let hi2 = dir.path().join("hi2.txt");
        fs::write(&hi, b"manual replacement").expect("write hi");
        fs::write(&hi2, b"hi2").expect("write hi2");

        let snapshot = TurnDiffFileSnapshot {
            before_path: PathBuf::from("hi.txt"),
            after_path: PathBuf::from("hi2.txt"),
            before: Some(TurnDiffFileContent {
                bytes: b"hi".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
            after: Some(TurnDiffFileContent {
                bytes: b"hi2".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
        };

        restore_code_to_snapshots(dir.path(), &[snapshot]).expect("restore snapshot");

        assert_eq!(fs::read(&hi).expect("read hi"), b"hi");
        assert!(!hi2.exists());
    }

    #[test]
    fn apply_file_snapshot_preserves_git_staging_area() {
        if !git_available() {
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let user_file = dir.path().join("user_file.txt");
        let ai_file = dir.path().join("ai_file.txt");
        fs::write(&user_file, b"user v1\n").expect("write user file");
        fs::write(&ai_file, b"ai v1\n").expect("write ai file");
        run_git(dir.path(), &["init", "--initial-branch=main"]);
        run_git(dir.path(), &["config", "user.name", "Codex Tests"]);
        run_git(
            dir.path(),
            &["config", "user.email", "codex-tests@example.com"],
        );
        run_git(dir.path(), &["add", "user_file.txt", "ai_file.txt"]);
        run_git(dir.path(), &["commit", "-m", "seed"]);

        fs::write(&user_file, b"user v2 staged\n").expect("write staged user file");
        run_git(dir.path(), &["add", "user_file.txt"]);
        fs::write(&ai_file, b"ai v2\n").expect("write ai file after turn");

        let snapshot = TurnDiffFileSnapshot {
            before_path: PathBuf::from("ai_file.txt"),
            after_path: PathBuf::from("ai_file.txt"),
            before: Some(TurnDiffFileContent {
                bytes: b"ai v1\n".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
            after: Some(TurnDiffFileContent {
                bytes: b"ai v2\n".to_vec(),
                mode: TurnDiffFileMode::Regular,
            }),
        };

        apply_file_snapshot(dir.path(), &snapshot).expect("apply snapshot");

        assert_eq!(fs::read(&ai_file).expect("read ai file"), b"ai v1\n");
        assert_eq!(
            fs::read(&user_file).expect("read user file"),
            b"user v2 staged\n"
        );
        let status = git_output(dir.path(), &["status", "--porcelain"]);
        assert!(
            status.contains("M  user_file.txt"),
            "staged user file should stay staged, status was: {status:?}"
        );
    }

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn run_git(cwd: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_output(cwd: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("git stdout is utf8")
    }
}

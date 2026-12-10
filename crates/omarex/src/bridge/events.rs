use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::time::{Duration, Instant};

use omarchy_theme::{NotificationRequest, NotificationTarget, NotificationUrgency, ThemeEvent};
use rex_proto::DownloadResult;
use rex_proto::types::{
    ClipboardWrittenEvent, InitialWindowSpec, ServerEvent, SessionCreateRequest, SessionEvent,
    SessionSummary, TerminalPortsResponse,
};
use tr3x_bridge::{
    ProtoPromptOutcome, build_proto_keymap_request, dispatch_proto_queued_actions,
    handle_proto_perform_request, into_proxy_reply_error, keymap_changed_needs_refresh,
    on_proto_prompt_ended, on_proto_prompt_requested, plan_proto_remote_call,
};
use ui_chrome::{FilePickerEntry, FilePickerPurpose, Osc94Progress, Osc94State, ToastSeverity};
use vt_engine::{ProgramStatusState, ProgressState, TerminalEvent};

use crate::audio_chime::ChimeKind;

use crate::host_manager::{
    DataStreamEvent, DataStreamEventKind, HostCommand, LOCAL_HOST_ID, RuntimeEvent,
};
use crate::workspace::{
    BlockKey, HostEntry, HostStatus, OwnershipDecision, OwnershipTrigger, SessionKey,
    SessionWarmth, theme_palette_to_rex_args,
};

use super::*;

impl OmarexController {
    // =========================================================================
    // 2. RuntimeEvent Reducer (`HostManager` -> Controller)
    // =========================================================================

    /// Processes an asynchronous [`RuntimeEvent`] emitted by [`HostManager`].
    pub fn process_runtime_event(&mut self, event: RuntimeEvent, now: Instant) {
        self.process_runtime_event_multi(event, &mut [], None, now);
    }

    /// Processes an asynchronous [`RuntimeEvent`] across shared controller state and all open
    /// [`WindowContext`]s, routing window-scoped completions to their initiating window and
    /// broadcasting global state/theme/keymap updates across every open window.
    pub fn process_runtime_event_multi(
        &mut self,
        event: RuntimeEvent,
        contexts: &mut [&mut WindowContext],
        preferred_idx: Option<usize>,
        now: Instant,
    ) {
        let pref_idx = if contexts.is_empty() {
            None
        } else {
            Some(preferred_idx.filter(|&i| i < contexts.len()).unwrap_or(0))
        };
        if !matches!(
            event,
            RuntimeEvent::DataStream(_)
                | RuntimeEvent::ClientsListed { .. }
                | RuntimeEvent::HostsListUpdated { .. }
                | RuntimeEvent::TransferProgress { .. }
                | RuntimeEvent::DirListed { .. }
                | RuntimeEvent::DownloadFinished { .. }
                | RuntimeEvent::PromptRequested { .. }
                | RuntimeEvent::PromptEnded { .. }
                | RuntimeEvent::NotificationClicked(_)
        ) {
            self.mark_redraw_all(contexts);
        } else if matches!(event, RuntimeEvent::HostsListUpdated { .. }) {
            // Diagnostics HUD / sidebar host list may be open on any window.
            self.mark_redraw_all(contexts);
        }
        match event {
            RuntimeEvent::HostConnected {
                host_id,
                client_id,
                resumed,
                api_revision,
            } => {
                let host = self.ensure_host_entry(&host_id);
                let prev_server_host = host.server_host_id().map(str::to_owned);
                host.status = HostStatus::Connected {
                    client_id,
                    server_host_id: prev_server_host,
                    api_revision,
                    resumed,
                };
            }

            RuntimeEvent::HostDisconnected {
                host_id,
                will_reconnect,
                reason,
            } => {
                let host_label = self.host_display_label(&host_id);
                if let Some(host) = self.workspace.host_mut(&host_id) {
                    host.mark_disconnected(if will_reconnect {
                        HostStatus::Reconnecting {
                            reason: reason.clone(),
                        }
                    } else {
                        HostStatus::Disconnected
                    });
                }
                if !will_reconnect {
                    self.block_transfers.retain(|k, _| k.host_id != host_id);
                    self.teardown_tunnels_for_host(&host_id);
                    self.push_toast_on_window(
                        contexts,
                        pref_idx,
                        ToastSeverity::Warning,
                        format!("Disconnected from {host_label}"),
                        reason,
                    );
                }
                if host_id == LOCAL_HOST_ID {
                    if self.tailscale_action.is_busy() {
                        self.tailscale_action = AsyncActionState::Idle;
                    }
                    if !will_reconnect && self.server_action.is_busy() {
                        self.server_action = AsyncActionState::Idle;
                    }
                    self.refresh_open_settings_modals(contexts);
                }
            }

            RuntimeEvent::HostError {
                host_id,
                context,
                message,
            } => {
                tracing::warn!(host = %host_id, %context, %message, "host runtime error");
                let host_label = self.host_display_label(&host_id);
                if context == "com.superlogical.terminal.resize" {
                    self.workspace.invalidate_host_sent_resizes(&host_id);
                }
                if let Some(host) = self.workspace.host_mut(&host_id)
                    && (matches!(
                        host.status,
                        HostStatus::Disconnected | HostStatus::Connecting
                    ) || (context == "connect"
                        && matches!(host.status, HostStatus::Reconnecting { .. })))
                {
                    host.status = HostStatus::Error(message.clone());
                }
                self.push_toast_on_window(
                    contexts,
                    pref_idx,
                    ToastSeverity::Error,
                    format!("{host_label}: {context}"),
                    message,
                );
            }

            RuntimeEvent::ClientsListed { host_id, clients } => {
                let my_client_id = self
                    .workspace
                    .host(&host_id)
                    .and_then(HostEntry::client_id)
                    .map(str::to_owned);
                let mut attached = HashSet::new();
                for client in clients.clients {
                    if my_client_id.as_deref() == Some(client.client_id.as_str()) {
                        continue;
                    }
                    // Track other GUI app windows (ignore headless CLI/daemon/sync helpers).
                    let is_app = client
                        .info
                        .as_ref()
                        .and_then(|i| i.kind.as_deref())
                        .is_none_or(|k| k.eq_ignore_ascii_case("app"));
                    if is_app {
                        for sid in client.session_ids {
                            attached.insert(sid);
                        }
                    }
                }
                self.other_app_attached_sessions.insert(host_id, attached);
            }

            RuntimeEvent::BootstrapReady {
                host_id, bootstrap, ..
            } => {
                let host = self.ensure_host_entry(&host_id);

                let api_rev = match &host.status {
                    HostStatus::Connected { api_revision, .. } => *api_revision,
                    _ => rex_proto::TARGET_API_REVISION,
                };

                // Preserve pre-issued data tickets before consuming `bootstrap`.
                let mut tickets: HashMap<(String, String), String> = HashMap::new();
                for grant in &bootstrap.data_tickets {
                    tickets.insert(
                        (grant.session_id.clone(), grant.block_id.clone()),
                        grant.ticket.clone(),
                    );
                }

                let selected_id = bootstrap
                    .selected_session
                    .as_ref()
                    .map(|s| s.session.session_id.clone());
                let updated_session_ids: Vec<String> = bootstrap
                    .selected_session
                    .iter()
                    .chain(bootstrap.attached_sessions.iter())
                    .map(|s| s.session.session_id.clone())
                    .collect();
                let server_restarted = host.apply_bootstrap(*bootstrap, api_rev);
                if server_restarted {
                    // The Rex server instance restarted (restoring sessions & trusted OSC 7577
                    // programs): evict stale pre-restart VT runtimes and stream tracking so fresh
                    // `GHOSTSNP` snapshots open cleanly for every active window.
                    let mut stale_stream_sessions: Vec<String> = self
                        .block_states
                        .iter()
                        .filter(|(k, s)| {
                            k.host_id == host_id && s.stream_state == BlockStreamState::Open
                        })
                        .map(|(k, _)| k.session_id.clone())
                        .collect();
                    stale_stream_sessions.sort();
                    stale_stream_sessions.dedup();
                    self.pane_store.evict_host(&host_id, None);
                    self.block_states.retain(|k, _| k.host_id != host_id);
                    self.block_transfers.retain(|k, _| k.host_id != host_id);
                    self.workspace.invalidate_host_sent_resizes(&host_id);
                    for session_id in stale_stream_sessions {
                        self.send_command(HostCommand::EvictSessionStreams {
                            host_id: host_id.clone(),
                            session_id,
                            disown: false,
                        });
                    }
                    if host_id == LOCAL_HOST_ID
                        && let LaunchMode::EphemeralCommand { phase, .. } = &mut self.launch_mode
                    {
                        let ephemeral_still_exists = if contexts.is_empty() {
                            self.win
                                .session_lifecycle
                                .ephemeral_session()
                                .is_some_and(|sk| self.workspace.session(sk).is_some())
                        } else {
                            contexts.iter().any(|c| {
                                c.state
                                    .session_lifecycle
                                    .ephemeral_session()
                                    .is_some_and(|sk| self.workspace.session(sk).is_some())
                            })
                        };
                        if !ephemeral_still_exists {
                            *phase = EphemeralSpawnPhase::AwaitingBootstrap;
                        }
                    }
                }
                if host_id == LOCAL_HOST_ID {
                    self.tailscale_action = AsyncActionState::Idle;
                    self.server_action = AsyncActionState::Idle;
                    self.refresh_open_settings_modals(contexts);
                }
                let updated_set: HashSet<SessionKey> = updated_session_ids
                    .iter()
                    .map(|sid| SessionKey::new(host_id.clone(), sid.clone()))
                    .collect();
                for sk in &updated_set {
                    self.prune_stale_session_blocks(sk);
                }

                // Standalone `-e <cmd>` mode: spawn an ephemeral Rex session for the command
                // instead of attaching to the user's workspace sessions.
                if let LaunchMode::EphemeralCommand { spec, phase } = &mut self.launch_mode
                    && host_id == LOCAL_HOST_ID
                {
                    if *phase == EphemeralSpawnPhase::AwaitingBootstrap {
                        *phase = EphemeralSpawnPhase::SpawnRequested;
                        let spec = spec.clone();
                        let label = spec
                            .command
                            .first()
                            .and_then(|s| Path::new(s).file_name())
                            .and_then(|s| s.to_str())
                            .map(|prog| format!("omarex-run-{prog}"))
                            .unwrap_or_else(|| "omarex-run".to_owned());
                        let layout = self
                            .build_shell_layout_spec(Some(&spec.command), spec.wait_after_command);
                        let origin_window_id = pref_idx.map(|i| contexts[i].id);
                        self.send_command(HostCommand::CreateCommandSession {
                            host_id: host_id.clone(),
                            request: SessionCreateRequest {
                                label: Some(label),
                                initial_windows: Some(vec![InitialWindowSpec {
                                    window_label: None,
                                    layout,
                                }]),
                            },
                            origin_window_id,
                        });
                    }
                } else {
                    let no_active_session = if contexts.is_empty() {
                        self.workspace.active_session.is_none()
                    } else {
                        contexts.iter().all(|c| c.active_session.is_none())
                    };
                    if no_active_session {
                        let target_idx = if contexts.is_empty() {
                            None
                        } else {
                            contexts
                                .iter()
                                .position(|c| c.active_session.is_none())
                                .or(pref_idx)
                        };
                        self.with_target_window_or_self(contexts, target_idx, |ctrl| {
                            // Explicit `--session <name>` filter takes top priority (preserves CLI/headless).
                            if ctrl.preferred_session_filter.is_some() {
                                if let Some(chosen_sess) =
                                    ctrl.pick_initial_session_id(&host_id, selected_id.as_deref())
                                {
                                    let sk = SessionKey::new(host_id.clone(), chosen_sess);
                                    ctrl.activate_session(sk.clone(), &tickets);
                                    ctrl.maybe_hydrate_session_metadata(&sk);
                                }
                            } else if let Some(launch_cwd) = ctrl.default_working_dir.clone()
                                && host_id == LOCAL_HOST_ID
                                && !ctrl.read_only
                            {
                                let home_dir = std::env::var("HOME").ok();
                                let is_home_cwd = home_dir
                                    .as_deref()
                                    .is_some_and(|h| Path::new(&launch_cwd) == Path::new(h));
                                let other_attached = ctrl.other_app_attached_sessions.get(&host_id);
                                let reusable = if is_home_cwd {
                                    ctrl.find_preferred_terminal_session(&host_id, other_attached)
                                } else {
                                    None
                                };

                                if let Some(chosen_sess) = reusable {
                                    let sk = SessionKey::new(host_id.clone(), chosen_sess);
                                    ctrl.activate_session(sk.clone(), &tickets);
                                    ctrl.maybe_hydrate_session_metadata(&sk);
                                } else {
                                    let label = ctrl.new_terminal_session_label(
                                        &host_id,
                                        Some(&launch_cwd),
                                        true,
                                    );
                                    let layout = ctrl.build_shell_layout_spec_with_cwd(
                                        Some(&launch_cwd),
                                        None,
                                        false,
                                    );
                                    ctrl.send_command(HostCommand::NewSession {
                                        host_id: host_id.clone(),
                                        request: SessionCreateRequest {
                                            label,
                                            initial_windows: Some(vec![InitialWindowSpec {
                                                window_label: None,
                                                layout,
                                            }]),
                                        },
                                        open_in_new_window: false,
                                        origin_window_id: None,
                                    });
                                }
                            } else if let Some(chosen_sess) =
                                ctrl.pick_initial_session_id(&host_id, selected_id.as_deref())
                            {
                                let sk = SessionKey::new(host_id.clone(), chosen_sess);
                                ctrl.activate_session(sk.clone(), &tickets);
                                ctrl.maybe_hydrate_session_metadata(&sk);
                            } else if host_id == LOCAL_HOST_ID && !ctrl.read_only {
                                // Empty local server: spin up an initial shell session (named by the server).
                                let label = ctrl.new_terminal_session_label(&host_id, None, false);
                                let layout = ctrl.build_shell_layout_spec(None, false);
                                ctrl.send_command(HostCommand::NewSession {
                                    host_id: host_id.clone(),
                                    request: SessionCreateRequest {
                                        label,
                                        initial_windows: Some(vec![InitialWindowSpec {
                                            window_label: None,
                                            layout,
                                        }]),
                                    },
                                    open_in_new_window: false,
                                    origin_window_id: None,
                                });
                            }
                        });
                    } else if contexts.is_empty() {
                        self.reconcile_active_session_after_bootstrap(
                            &host_id,
                            &updated_set,
                            &tickets,
                            selected_id.as_deref(),
                            server_restarted,
                        );
                    } else {
                        // Sync EVERY open window viewing a session on `host_id` — including
                        // non-default sessions not returned in `bootstrap.selected_session`!
                        for ctx in contexts.iter_mut() {
                            self.with_window_context(ctx, |ctrl| {
                                ctrl.reconcile_active_session_after_bootstrap(
                                    &host_id,
                                    &updated_set,
                                    &tickets,
                                    selected_id.as_deref(),
                                    server_restarted,
                                );
                            });
                        }
                    }
                }
            }

            RuntimeEvent::SessionCreatedAndAttached {
                host_id,
                session_id,
                view,
                open_in_new_window,
                origin_window_id,
                ..
            } => {
                let sk = SessionKey::new(host_id.clone(), session_id.clone());
                let focused_block = active_window_of_view(&view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);
                let label = view.label.clone();
                if let Some(host) = self.workspace.host_mut(&host_id) {
                    host.on_session_created(SessionSummary {
                        session_id: session_id.clone(),
                        label,
                    });
                }
                if let Some(sess) = self.workspace.session_mut(&sk) {
                    sess.apply_view(*view);
                    if open_in_new_window {
                        sess.warmth = SessionWarmth::Active;
                    }
                }
                self.prune_stale_session_blocks(&sk);
                self.collapsed_hosts.remove(&host_id);
                self.set_session_collapsed(&host_id, &session_id, false);
                if open_in_new_window {
                    self.workspace.pinned_sessions.insert(sk.clone());
                    self.open_active_window_streams(&sk, &HashMap::new());
                    self.maybe_hydrate_session_metadata(&sk);
                    if let Some(bid) = &focused_block {
                        let key = BlockKey::new(host_id, session_id, bid.clone());
                        self.workspace.invalidate_sent_resize(&key);
                        self.maybe_claim_ownership(&key, OwnershipTrigger::ExplicitInteractOrFit);
                    }
                    self.pending_new_windows.push(PendingNewWindow::Session {
                        session: sk,
                        focused_block,
                    });
                } else {
                    let target_idx = if contexts.is_empty() {
                        None
                    } else if let Some(oid) = origin_window_id {
                        // Never hijack an unrelated focused window if the requester closed!
                        contexts
                            .iter()
                            .position(|c| c.id == oid)
                            .or_else(|| contexts.iter().position(|c| c.active_session.is_none()))
                    } else {
                        contexts
                            .iter()
                            .position(|c| c.active_session.is_none())
                            .or(pref_idx)
                    };
                    if let Some(idx) = target_idx {
                        let sk_c = sk.clone();
                        let focused_c = focused_block.clone();
                        self.with_window_context(contexts[idx], |ctrl| {
                            ctrl.activate_session(sk_c, &HashMap::new());
                            ctrl.ui.focus.focus_terminal(focused_c);
                            ctrl.win.force_immediate_resize = true;
                        });
                    } else if contexts.is_empty() {
                        self.activate_session(sk.clone(), &HashMap::new());
                        self.ui.focus.focus_terminal(focused_block.clone());
                        self.win.force_immediate_resize = true;
                    }
                    self.open_active_window_streams(&sk, &HashMap::new());
                    self.maybe_hydrate_session_metadata(&sk);
                    if let Some(bid) = focused_block {
                        let key = BlockKey::new(host_id, session_id, bid);
                        self.workspace.invalidate_sent_resize(&key);
                        self.maybe_claim_ownership(&key, OwnershipTrigger::ExplicitInteractOrFit);
                    }
                }
            }

            RuntimeEvent::TabTransferStarting {
                host_id,
                source_session_id,
                block_ids,
                ..
            } => {
                for bid in block_ids {
                    self.block_transfers.insert(
                        BlockKey::new(host_id.clone(), source_session_id.clone(), bid),
                        BlockTransferPhase::InFlight,
                    );
                }
            }

            RuntimeEvent::TabTransferFailed {
                host_id,
                source_session_id,
                block_ids,
                ..
            } => {
                for bid in block_ids {
                    let key = BlockKey::new(host_id.clone(), source_session_id.clone(), bid);
                    let phase = self.block_transfers.remove(&key);
                    if phase == Some(BlockTransferPhase::SourceClosedInFlight)
                        && self.workspace.block(&key).is_none()
                    {
                        self.remove_closed_block(&key, contexts);
                    }
                }
            }

            RuntimeEvent::TabTransferredToNewWindow {
                host_id,
                source_session_id,
                target_session_id,
                window_id: _,
                target_view,
                source_view,
                ..
            } => {
                let target_sk = SessionKey::new(host_id.clone(), target_session_id.clone());
                let source_sk = SessionKey::new(host_id.clone(), source_session_id.clone());
                let focused_block = active_window_of_view(&target_view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);
                let transferred_block_ids: Vec<String> = target_view
                    .windows
                    .iter()
                    .flat_map(|w| w.layers.iter())
                    .flat_map(|l| l.blocks.iter())
                    .filter_map(|b| b.block_id.clone())
                    .collect();

                let label = target_view.label.clone();
                if let Some(host) = self.workspace.host_mut(&host_id) {
                    host.on_session_created(SessionSummary {
                        session_id: target_session_id.clone(),
                        label,
                    });
                }
                if let Some(sess) = self.workspace.session_mut(&target_sk) {
                    sess.apply_view(*target_view);
                    sess.warmth = SessionWarmth::Active;
                }
                if let Some(src_view) = source_view {
                    if let Some(sess) = self.workspace.session_mut(&source_sk) {
                        sess.apply_view(*src_view);
                    }
                    // Keep `block_transfers` intact during `prune_stale_session_blocks` so
                    // transferred blocks are not prematurely evicted before `rekey_block` runs.
                    self.prune_stale_session_blocks(&source_sk);
                }

                for bid in transferred_block_ids {
                    let old_key =
                        BlockKey::new(host_id.clone(), source_session_id.clone(), bid.clone());
                    let new_key =
                        BlockKey::new(host_id.clone(), target_session_id.clone(), bid.clone());
                    self.block_transfers.remove(&old_key);
                    let _ = self.pane_store.rekey_block(&old_key, new_key.clone());
                    if let Some(mut prev_state) = self.block_states.remove(&old_key) {
                        prev_state.stream_state = BlockStreamState::NeverOpened;
                        prev_state.metadata_hydrated = false;
                        prev_state.ports_queried = false;
                        self.block_states.insert(new_key.clone(), prev_state);
                    }
                    for tun in &mut self.active_tunnels {
                        if tun.source_block == old_key {
                            tun.source_block = new_key.clone();
                        }
                    }
                    if contexts.is_empty() {
                        if let Some(cm) = self.win.copy_mode.as_mut()
                            && cm.block_key == old_key
                        {
                            cm.block_key = new_key.clone();
                        }
                    } else {
                        for ctx in contexts.iter_mut() {
                            if let Some(cm) = ctx.state.copy_mode.as_mut()
                                && cm.block_key == old_key
                            {
                                cm.block_key = new_key.clone();
                            }
                        }
                    }
                    // `session.transfer_window` closes streams on the source session; reopen on `target_session_id`.
                    if self.mark_stream_open(&new_key) {
                        self.send_command(HostCommand::OpenBlockStream {
                            host_id: new_key.host_id.clone(),
                            session_id: new_key.session_id.clone(),
                            block_id: new_key.block_id.clone(),
                            ticket: None,
                        });
                    }
                    self.workspace.invalidate_sent_resize(&new_key);
                    self.maybe_claim_ownership(&new_key, OwnershipTrigger::ExplicitInteractOrFit);
                }

                // Sweep any residual source blocks whose `BlockClosed` raced with this transfer
                // but were NOT present in `target_view`.
                let residual_closed: Vec<BlockKey> = self
                    .block_transfers
                    .iter()
                    .filter(|(k, phase)| {
                        k.host_id == host_id
                            && k.session_id == source_session_id
                            && **phase == BlockTransferPhase::SourceClosedInFlight
                            && self.workspace.block(k).is_none()
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for stale_key in residual_closed {
                    self.block_transfers.remove(&stale_key);
                    self.remove_closed_block(&stale_key, contexts);
                }

                self.collapsed_hosts.remove(&host_id);
                self.set_session_collapsed(&host_id, &target_session_id, false);
                self.workspace.pinned_sessions.insert(target_sk.clone());
                self.maybe_hydrate_session_metadata(&target_sk);

                let src_focused = self
                    .workspace
                    .session(&source_sk)
                    .and_then(|s| s.view.as_ref())
                    .and_then(active_window_of_view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);
                if contexts.is_empty() {
                    if self.workspace.active_session.as_ref() == Some(&source_sk) {
                        self.ui.on_session_view_changed(src_focused);
                    }
                } else {
                    for ctx in contexts.iter_mut() {
                        if ctx.active_session.as_ref() == Some(&source_sk) {
                            ctx.ui.on_session_view_changed(src_focused.clone());
                        }
                    }
                }

                self.pending_new_windows.push(PendingNewWindow::Session {
                    session: target_sk,
                    focused_block,
                });
            }

            RuntimeEvent::WindowCreated {
                host_id,
                session_id,
                window_id,
                block_ids,
                view,
                origin_window_id,
                ..
            } => {
                let sk = SessionKey::new(host_id.clone(), session_id.clone());
                self.collapsed_hosts.remove(&host_id);
                self.set_session_collapsed(&host_id, &session_id, false);

                let focused_from_view = if let Some(v) = view {
                    let primary = active_window_of_view(&v)
                        .and_then(primary_block_id_of_window)
                        .map(str::to_owned);
                    if let Some(sess) = self.workspace.session_mut(&sk) {
                        sess.apply_view(*v);
                    }
                    self.prune_stale_session_blocks(&sk);
                    primary
                } else {
                    if let Some(sess) = self.workspace.session_mut(&sk)
                        && let Some(v) = &mut sess.view
                    {
                        v.active_window_id = Some(window_id);
                    }
                    if self
                        .workspace
                        .begin_unsolicited_view_fetch(&host_id, &session_id)
                    {
                        self.send_command(HostCommand::FetchView {
                            host_id: host_id.clone(),
                            session_id: session_id.clone(),
                        });
                    }
                    None
                };

                let target_block = block_ids.first().cloned().or(focused_from_view);
                if contexts.is_empty() {
                    if self.workspace.active_session.as_ref() != Some(&sk) {
                        self.activate_session(sk.clone(), &HashMap::new());
                    }
                    if target_block.is_some() {
                        self.ui.focus.focus_terminal(target_block.clone());
                    }
                    self.win.force_immediate_resize = true;
                } else {
                    let req_idx = if let Some(oid) = origin_window_id {
                        contexts
                            .iter()
                            .position(|c| c.id == oid)
                            .or_else(|| find_window_viewing_session(contexts, &sk, pref_idx))
                    } else {
                        find_window_viewing_session(contexts, &sk, pref_idx)
                            .or_else(|| contexts.iter().position(|c| c.active_session.is_none()))
                            .or_else(|| (contexts.len() == 1).then_some(0))
                    };
                    for (idx, ctx) in contexts.iter_mut().enumerate() {
                        if Some(idx) == req_idx {
                            let sk_c = sk.clone();
                            let tb = target_block.clone();
                            self.with_window_context(ctx, |ctrl| {
                                if ctrl.workspace.active_session.as_ref() != Some(&sk_c) {
                                    ctrl.activate_session(sk_c, &HashMap::new());
                                }
                                if tb.is_some() {
                                    ctrl.ui.focus.focus_terminal(tb);
                                }
                                ctrl.win.force_immediate_resize = true;
                            });
                        } else if ctx.active_session.as_ref() == Some(&sk) {
                            ctx.ui.on_session_view_changed(target_block.clone());
                            ctx.state.force_immediate_resize = true;
                        }
                    }
                }
                self.open_active_window_streams(&sk, &HashMap::new());
                for bid in &block_ids {
                    let key = BlockKey::new(host_id.clone(), session_id.clone(), bid.clone());
                    if self.mark_stream_open(&key) {
                        self.send_command(HostCommand::OpenBlockStream {
                            host_id: key.host_id.clone(),
                            session_id: key.session_id.clone(),
                            block_id: key.block_id.clone(),
                            ticket: None,
                        });
                    }
                    self.workspace.invalidate_sent_resize(&key);
                    self.maybe_claim_ownership(&key, OwnershipTrigger::ExplicitInteractOrFit);
                }
                if block_ids.is_empty()
                    && let Some(bid) = target_block
                {
                    let key = BlockKey::new(host_id, session_id, bid);
                    self.workspace.invalidate_sent_resize(&key);
                    self.maybe_claim_ownership(&key, OwnershipTrigger::ExplicitInteractOrFit);
                }
                self.maybe_hydrate_session_metadata(&sk);
            }

            RuntimeEvent::CommandSessionReady {
                host_id,
                session_id,
                view,
                origin_window_id,
            } => {
                if let LaunchMode::EphemeralCommand { phase, .. } = &mut self.launch_mode {
                    *phase = EphemeralSpawnPhase::Running;
                }
                let sk = SessionKey::new(host_id.clone(), session_id.clone());
                let focused_block = active_window_of_view(&view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);
                let label = view.label.clone();
                if let Some(host) = self.workspace.host_mut(&host_id) {
                    host.on_session_created(SessionSummary {
                        session_id: session_id.clone(),
                        label,
                    });
                }
                if let Some(sess) = self.workspace.session_mut(&sk) {
                    sess.apply_view(*view);
                }
                self.prune_stale_session_blocks(&sk);
                let target_idx = if contexts.is_empty() {
                    None
                } else if let Some(oid) = origin_window_id {
                    contexts
                        .iter()
                        .position(|c| c.id == oid)
                        .or_else(|| contexts.iter().position(|c| c.active_session.is_none()))
                        .or(pref_idx)
                } else {
                    contexts
                        .iter()
                        .position(|c| c.active_session.is_none())
                        .or(pref_idx)
                };
                if let Some(idx) = target_idx {
                    let sk_c = sk.clone();
                    let fb = focused_block.clone();
                    self.with_window_context(contexts[idx], |ctrl| {
                        ctrl.win.session_lifecycle.set_ephemeral(sk_c.clone());
                        ctrl.activate_session(sk_c, &HashMap::new());
                        ctrl.ui.on_session_view_changed(fb);
                    });
                } else {
                    self.win.session_lifecycle.set_ephemeral(sk.clone());
                    self.activate_session(sk.clone(), &HashMap::new());
                    self.ui.on_session_view_changed(focused_block.clone());
                }
                self.open_active_window_streams(&sk, &HashMap::new());
                if let Some(bid) = focused_block {
                    self.maybe_claim_ownership(
                        &BlockKey::new(host_id, session_id, bid),
                        OwnershipTrigger::ExplicitInteractOrFit,
                    );
                }
            }

            RuntimeEvent::SessionViewUpdated {
                host_id,
                session_id,
                view,
                ..
            } => {
                let sk = SessionKey::new(host_id.clone(), session_id.clone());
                let focused_block = active_window_of_view(&view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);

                let needs_catchup = self
                    .workspace
                    .session_mut(&sk)
                    .is_some_and(|s| s.apply_view(*view));
                self.prune_stale_session_blocks(&sk);
                if needs_catchup {
                    self.send_command(HostCommand::FetchView {
                        host_id: host_id.clone(),
                        session_id: session_id.clone(),
                    });
                }

                // Batch-hydrate initial OSC 7501 `program_status` for any newly discovered blocks.
                self.maybe_hydrate_session_metadata(&sk);

                let mut any_viewing = false;
                if contexts.is_empty() {
                    if self.workspace.active_session.as_ref() == Some(&sk) {
                        self.ui.on_session_view_changed(focused_block.clone());
                        any_viewing = true;
                    }
                } else {
                    for ctx in contexts.iter_mut() {
                        if ctx.active_session.as_ref() == Some(&sk) {
                            ctx.ui.on_session_view_changed(focused_block.clone());
                            any_viewing = true;
                        }
                    }
                }
                if any_viewing {
                    self.open_active_window_streams(&sk, &HashMap::new());
                    if let Some(bid) = focused_block {
                        self.maybe_claim_ownership(
                            &BlockKey::new(host_id, session_id, bid),
                            OwnershipTrigger::AttachOrView,
                        );
                    }
                }
            }

            RuntimeEvent::SessionViewFetchFailed {
                host_id,
                session_id,
                session_not_found,
            } => {
                self.workspace
                    .clear_view_fetch_in_flight(&host_id, &session_id);
                if session_not_found {
                    self.cleanup_removed_session_multi(&host_id, &session_id, contexts);
                }
            }

            RuntimeEvent::SessionMetadataHydrated {
                host_id,
                session_id,
                blocks,
            } => {
                for meta in &blocks {
                    let key = BlockKey::new(&host_id, &session_id, &meta.block_id);
                    let entry = self.block_states.entry(key).or_default();
                    if let Some(latest_unix) = meta
                        .program_statuses
                        .iter()
                        .filter_map(|r| parse_rfc3339_unix_secs(&r.updated_at))
                        .max()
                    {
                        entry.updated_unix = Some(latest_unix);
                    }
                    let records: Vec<tr3x_bridge::ProgramStatusRecord> = meta
                        .program_statuses
                        .iter()
                        .map(|r| program_status_from_proto(r, false))
                        .collect();
                    if let Some(rolled) = rollup_records(&records) {
                        let st = map_tr3x_state_to_vt(rolled.state);
                        entry.chime.get_or_insert(ChimeTracker {
                            last_state: st,
                            last_chime_at: Some(now),
                        });
                    }
                }
                let updated = self
                    .workspace
                    .apply_hydrated_metadata(&host_id, &session_id, blocks);
                self.win.metadata_hydrated_count =
                    self.win.metadata_hydrated_count.saturating_add(updated);
            }

            RuntimeEvent::KeymapUpdated {
                host_id, keymap, ..
            } => {
                self.store_host_keymap(host_id, keymap);
                if contexts.is_empty() {
                    self.refresh_which_key_overlay();
                } else {
                    for ctx in contexts.iter_mut() {
                        self.with_window_context(ctx, |ctrl| {
                            ctrl.refresh_which_key_overlay();
                            ctrl.win.needs_redraw = true;
                        });
                    }
                }
            }

            RuntimeEvent::HostsListUpdated { .. } => {}

            RuntimeEvent::ControlEvent { host_id, event, .. } => {
                self.handle_control_event_multi(&host_id, *event, contexts, pref_idx, now);
            }

            RuntimeEvent::PromptRequested {
                host_id, request, ..
            } => match on_proto_prompt_requested(&mut self.prompts, &request, now) {
                ProtoPromptOutcome::Opened => {
                    if let Some(session) = self.prompts.active().cloned() {
                        let call_id = session.call_id.clone();
                        self.with_target_window_or_self(contexts, pref_idx, |ctrl| {
                            ctrl.cleanup_modal_companion(true, now);
                            ctrl.win.modal_companion =
                                ModalCompanion::RexPrompt { host_id, call_id };
                            ctrl.ui.open_rex_prompt(session);
                            ctrl.win.needs_redraw = true;
                        });
                    }
                }
                ProtoPromptOutcome::ImmediateReply(reply) => {
                    self.send_command(HostCommand::ClientReply {
                        host_id,
                        request: reply,
                    });
                }
            },

            RuntimeEvent::PromptEnded { event, .. } => {
                on_proto_prompt_ended(&mut self.prompts, &event);
                if contexts.is_empty() {
                    if matches!(
                        &self.win.modal_companion,
                        ModalCompanion::RexPrompt { call_id, .. } if call_id == &event.call_id
                    ) {
                        self.win.modal_companion = ModalCompanion::None;
                    }
                    if self.ui.dismiss_rex_prompt_if_matches(&event.call_id) {
                        self.win.needs_redraw = true;
                    }
                } else {
                    for ctx in contexts.iter_mut() {
                        if matches!(
                            &ctx.state.modal_companion,
                            ModalCompanion::RexPrompt { call_id, .. } if call_id == &event.call_id
                        ) {
                            ctx.state.modal_companion = ModalCompanion::None;
                        }
                        if ctx.ui.dismiss_rex_prompt_if_matches(&event.call_id) {
                            ctx.state.needs_redraw = true;
                        }
                    }
                }
            }

            RuntimeEvent::PerformRequested {
                host_id, request, ..
            } => {
                let local_uid = current_process_uid();
                let (cmd_opt, reply) = handle_proto_perform_request(&request, local_uid);
                if let Some(cmd) = cmd_opt {
                    self.with_target_window_or_self(contexts, pref_idx, |ctrl| {
                        ctrl.execute_client_command(&host_id, cmd, now);
                        ctrl.win.needs_redraw = true;
                    });
                }
                self.send_command(HostCommand::ClientReply {
                    host_id,
                    request: reply,
                });
            }

            RuntimeEvent::CallRequested {
                host_id, request, ..
            } => {
                let connected: Vec<String> = self
                    .workspace
                    .hosts
                    .values()
                    .filter(|h| matches!(h.status, HostStatus::Connected { .. }))
                    .map(|h| h.id.clone())
                    .collect();
                let refs: Vec<&str> = connected.iter().map(String::as_str).collect();
                let reply = match plan_proto_remote_call(&request, &refs) {
                    Ok(plan) => into_proxy_reply_error(
                        plan,
                        "not_implemented",
                        "remote multi-server proxy dispatch is not available in this session",
                    ),
                    Err(immediate_err) => immediate_err,
                };
                self.send_command(HostCommand::ClientReply {
                    host_id,
                    request: reply,
                });
            }

            RuntimeEvent::ClientActionCompleted {
                host_id, response, ..
            } => {
                let queued = dispatch_proto_queued_actions(&response);
                if !queued.is_empty() {
                    self.with_target_window_or_self(contexts, pref_idx, |ctrl| {
                        for cmd in queued {
                            ctrl.execute_client_command(&host_id, cmd, now);
                        }
                        ctrl.win.needs_redraw = true;
                    });
                }
            }

            RuntimeEvent::DataStream(stream_ev) => {
                self.handle_data_stream_event_multi(stream_ev, contexts, now);
            }

            RuntimeEvent::TransferProgress { .. } => {}

            RuntimeEvent::UploadFinished {
                host_id,
                session_id,
                block_id,
                result,
                ..
            } => {
                let sk = SessionKey::new(host_id, session_id);
                let toast_idx = find_window_viewing_session(contexts, &sk, pref_idx).or(pref_idx);
                match result {
                    Ok(res) => self.push_toast_on_window(
                        contexts,
                        toast_idx,
                        ToastSeverity::Success,
                        "File uploaded",
                        format!(
                            "Uploaded {} ({}) to {block_id}",
                            res.sanitized_name,
                            format_byte_size(res.bytes_uploaded),
                        ),
                    ),
                    Err(err) => self.push_toast_on_window(
                        contexts,
                        toast_idx,
                        ToastSeverity::Error,
                        "Upload failed",
                        err,
                    ),
                }
            }

            RuntimeEvent::DownloadFinished {
                host_id,
                transfer_id,
                result,
                ..
            } => {
                if self.cancelled_viewer_downloads.remove(&transfer_id) {
                    // Owning viewer tab or secondary OS window already closed: silently drop so
                    // late downloads never fall through to `open::that_detached`!
                    return;
                }
                let claiming_idx = if contexts.is_empty() {
                    None
                } else {
                    contexts
                        .iter()
                        .position(|c| c.state.pending_viewer_downloads.contains_key(&transfer_id))
                };
                if let Some(idx) = claiming_idx {
                    self.with_window_context(contexts[idx], |ctrl| {
                        if let Some(pending) =
                            ctrl.win.pending_viewer_downloads.remove(&transfer_id)
                        {
                            ctrl.apply_viewer_download_result(host_id, pending, result);
                            ctrl.win.needs_redraw = true;
                        }
                    });
                    return;
                }
                if contexts.is_empty()
                    && let Some(pending) = self.win.pending_viewer_downloads.remove(&transfer_id)
                {
                    self.apply_viewer_download_result(host_id, pending, result);
                    return;
                }
                let pending_qp = self.pending_quick_preview_downloads.remove(&transfer_id);
                match result {
                    Ok(DownloadResult::Downloaded {
                        remote_path,
                        local_path,
                        version,
                        ..
                    }) => {
                        self.downloaded_file_cache.insert(
                            (host_id.clone(), remote_path.clone()),
                            (local_path.clone(), version),
                        );
                        if let Some(qp) = pending_qp {
                            let spawn_err = if self.has_quick_preview_command() {
                                viewer::spawn_quick_preview_command(
                                    &self.settings.quick_preview_command,
                                    &local_path.to_string_lossy(),
                                    qp.line,
                                    qp.col,
                                )
                                .err()
                            } else {
                                None
                            };
                            if let Some(err) = spawn_err {
                                self.push_toast_on_window(
                                    contexts,
                                    pref_idx,
                                    ToastSeverity::Warning,
                                    "Quick preview failed",
                                    format!("{} ({err})", local_path.display()),
                                );
                                self.open_downloaded_file_in_viewer_on_window(
                                    contexts,
                                    pref_idx,
                                    &host_id,
                                    local_path,
                                    remote_path,
                                    qp,
                                );
                            } else if !self.has_quick_preview_command() {
                                self.open_downloaded_file_in_viewer_on_window(
                                    contexts,
                                    pref_idx,
                                    &host_id,
                                    local_path,
                                    remote_path,
                                    qp,
                                );
                            }
                        } else if let Err(err) = open::that_detached(&local_path) {
                            self.push_toast_on_window(
                                contexts,
                                pref_idx,
                                ToastSeverity::Warning,
                                "Downloaded file",
                                format!("Saved to {} (open failed: {err})", local_path.display()),
                            );
                        }
                    }
                    Ok(DownloadResult::NotModified { remote_path, .. }) => {
                        if let Some((cached_path, _)) = self
                            .downloaded_file_cache
                            .get(&(host_id.clone(), remote_path.clone()))
                            .cloned()
                            && cached_path.exists()
                        {
                            if let Some(qp) = pending_qp {
                                let spawn_err = if self.has_quick_preview_command() {
                                    viewer::spawn_quick_preview_command(
                                        &self.settings.quick_preview_command,
                                        &cached_path.to_string_lossy(),
                                        qp.line,
                                        qp.col,
                                    )
                                    .err()
                                } else {
                                    None
                                };
                                if let Some(err) = spawn_err {
                                    self.push_toast_on_window(
                                        contexts,
                                        pref_idx,
                                        ToastSeverity::Warning,
                                        "Quick preview failed",
                                        format!("{} ({err})", cached_path.display()),
                                    );
                                    self.open_downloaded_file_in_viewer_on_window(
                                        contexts,
                                        pref_idx,
                                        &host_id,
                                        cached_path,
                                        remote_path,
                                        qp,
                                    );
                                } else if !self.has_quick_preview_command() {
                                    self.open_downloaded_file_in_viewer_on_window(
                                        contexts,
                                        pref_idx,
                                        &host_id,
                                        cached_path,
                                        remote_path,
                                        qp,
                                    );
                                }
                            } else if let Err(err) = open::that_detached(&cached_path) {
                                self.push_toast_on_window(
                                    contexts,
                                    pref_idx,
                                    ToastSeverity::Warning,
                                    "Open cached file failed",
                                    format!("{} ({err})", cached_path.display()),
                                );
                            }
                        } else {
                            self.push_toast_on_window(
                                contexts,
                                pref_idx,
                                ToastSeverity::Info,
                                "File unchanged",
                                format!("Cached copy of {remote_path} is up to date"),
                            );
                        }
                    }
                    Err(err) => self.push_toast_on_window(
                        contexts,
                        pref_idx,
                        ToastSeverity::Error,
                        "Download failed",
                        err,
                    ),
                }
            }

            RuntimeEvent::ThemeChanged(ev) => {
                let pinned_theme = self.settings.theme_selection.is_pinned();
                if matches!(ev, ThemeEvent::PaletteChanged(_)) && pinned_theme {
                    return;
                }
                if self.theme.apply_event(ev) {
                    let rounding = self
                        .settings
                        .adaptive_rounding
                        .then_some(self.theme.rounding);
                    let prev_settings_gen = self.shared_settings_gen;
                    self.shared_settings_gen = self.shared_settings_gen.saturating_add(1);
                    if contexts.is_empty() {
                        self.ui.layout_cfg.hyprland_rounding = rounding;
                        if self.win.synced_settings_gen == prev_settings_gen {
                            self.win.synced_settings_gen = self.shared_settings_gen;
                        }
                        self.win.needs_redraw = true;
                    } else {
                        for ctx in contexts.iter_mut() {
                            ctx.ui.layout_cfg.hyprland_rounding = rounding;
                            if ctx.state.synced_settings_gen == prev_settings_gen {
                                ctx.state.synced_settings_gen = self.shared_settings_gen;
                            }
                            ctx.state.needs_redraw = true;
                        }
                    }
                    let mode_2031 = self.pane_store.apply_theme_all(&self.theme.palette);
                    if !self.read_only {
                        for (key, report_bytes) in mode_2031 {
                            // Never push Mode 2031 reports to closed/stale blocks that are no
                            // longer tracked in the live workspace.
                            if self.workspace.block(&key).is_none() {
                                continue;
                            }
                            if let Ok(data) = String::from_utf8(report_bytes) {
                                self.send_command(HostCommand::TerminalWrite {
                                    host_id: key.host_id,
                                    session_id: key.session_id,
                                    block_id: key.block_id,
                                    data,
                                });
                            }
                        }
                        if contexts.is_empty() {
                            self.push_theme_to_owned_blocks();
                        } else {
                            let mut seen = HashSet::new();
                            let sessions: Vec<SessionKey> = contexts
                                .iter()
                                .filter_map(|c| c.active_session.clone())
                                .filter(|sk| seen.insert(sk.clone()))
                                .collect();
                            for sk in sessions {
                                self.push_theme_to_owned_blocks_for_session(&sk);
                            }
                        }
                    }
                }
            }

            RuntimeEvent::NotificationClicked(target) => {
                let target_sk = SessionKey::new(target.host.clone(), target.session_id.clone());
                let target_idx =
                    find_window_viewing_session(contexts, &target_sk, pref_idx).or(pref_idx);
                self.with_target_window_or_self(contexts, target_idx, |ctrl| {
                    ctrl.focus_target_block(&target);
                    ctrl.win.needs_redraw = true;
                });
            }

            RuntimeEvent::DirListed {
                key: _,
                request_id,
                result,
            } => {
                let target_idx = if contexts.is_empty() {
                    None
                } else {
                    contexts.iter().position(|c| {
                        matches!(
                            &c.state.modal_companion,
                            ModalCompanion::FilePicker(s) if s.request_id == request_id
                        )
                    })
                };
                if let Some(idx) = target_idx {
                    self.with_window_context(contexts[idx], |ctrl| {
                        ctrl.apply_dir_listed_result(request_id, result);
                        ctrl.win.needs_redraw = true;
                    });
                } else if contexts.is_empty() {
                    self.apply_dir_listed_result(request_id, result);
                }
            }

            RuntimeEvent::ClipboardReadFinished { key, id: _, result } => {
                if !self.clipboard_enabled || self.read_only {
                    return;
                }
                let sk = SessionKey::new(key.host_id.clone(), key.session_id.clone());
                let toast_idx = find_window_viewing_session(contexts, &sk, pref_idx).or(pref_idx);
                match result {
                    Ok(text) => {
                        if self.apply_clipboard_with_dedup(&key, &text, now) {
                            self.push_toast_on_window(
                                contexts,
                                toast_idx,
                                ToastSeverity::Info,
                                "Remote clipboard copied",
                                format!("Copied {} bytes via OSC 52", text.len()),
                            );
                        }
                    }
                    Err(err) => {
                        self.push_toast_on_window(
                            contexts,
                            toast_idx,
                            ToastSeverity::Warning,
                            "Clipboard read failed",
                            err,
                        );
                    }
                }
            }

            RuntimeEvent::PortsListed { key, result } => {
                if let Ok(resp) = result
                    && let Some(blk) = self.workspace.block_mut(&key)
                {
                    blk.apply_ports_response(resp);
                }
            }

            RuntimeEvent::TunnelStarted {
                tunnel_id,
                key,
                tunnel_block_id,
                remote_port,
                local_port,
            } => {
                let was_cancelled = self.cancelling_tunnels.remove(&tunnel_id).is_some();
                let active_tun = if was_cancelled {
                    None
                } else {
                    self.active_tunnels
                        .iter_mut()
                        .find(|t| t.tunnel_id == tunnel_id)
                };
                if let Some(tun) = active_tun {
                    tun.phase = TunnelPhase::Running {
                        tunnel_block_id,
                        local_port,
                    };
                } else {
                    // Late start for a tunnel already cancelled/torn down while `Starting`:
                    // immediately close the remote tunnel block without opening a browser or toasting!
                    self.send_command(HostCommand::StopPortTunnel {
                        host_id: key.host_id,
                        session_id: key.session_id,
                        tunnel_block_id: Some(tunnel_block_id),
                        tunnel_id,
                    });
                    return;
                }
                let url = format!("http://127.0.0.1:{local_port}");
                if !self.read_only {
                    let _ = open::that_detached(&url);
                }
                let sk = SessionKey::new(key.host_id, key.session_id);
                let toast_idx = find_window_viewing_session(contexts, &sk, pref_idx).or(pref_idx);
                self.push_toast_on_window(
                    contexts,
                    toast_idx,
                    ToastSeverity::Info,
                    "Port forwarded",
                    format!("127.0.0.1:{local_port} → remote :{remote_port}"),
                );
            }

            RuntimeEvent::TunnelFailed {
                tunnel_id,
                key,
                remote_port,
                error,
            } => {
                if self.cancelling_tunnels.remove(&tunnel_id).is_some() {
                    return;
                }
                self.active_tunnels.retain(|t| t.tunnel_id != tunnel_id);
                let sk = SessionKey::new(key.host_id, key.session_id);
                let toast_idx = find_window_viewing_session(contexts, &sk, pref_idx).or(pref_idx);
                self.push_toast_on_window(
                    contexts,
                    toast_idx,
                    ToastSeverity::Warning,
                    format!("Forward :{remote_port} failed"),
                    error,
                );
            }

            RuntimeEvent::ServerStatusRefreshed { host_id, result } => {
                let ts_is_refresh = matches!(
                    &self.tailscale_action,
                    AsyncActionState::InFlight(label) if label == "refresh"
                );
                let srv_is_refresh = matches!(
                    &self.server_action,
                    AsyncActionState::InFlight(label) if label == "Refreshing…"
                );
                match result {
                    Ok(status) => {
                        if let Some(host) = self.workspace.host_mut(&host_id) {
                            host.tailscale_status = status.tailscale.clone();
                            host.server_status = Some(*status);
                        }
                        if host_id == LOCAL_HOST_ID {
                            if ts_is_refresh
                                || matches!(self.tailscale_action, AsyncActionState::Failed(_))
                            {
                                self.tailscale_action = AsyncActionState::Idle;
                            }
                            if srv_is_refresh
                                || matches!(self.server_action, AsyncActionState::Failed(_))
                            {
                                self.server_action = AsyncActionState::Idle;
                            }
                        }
                    }
                    Err(err) => {
                        if host_id == LOCAL_HOST_ID {
                            if ts_is_refresh || !self.tailscale_action.is_busy() {
                                self.tailscale_action = AsyncActionState::Failed(err.clone());
                            }
                            if srv_is_refresh || !self.server_action.is_busy() {
                                self.server_action = AsyncActionState::Failed(err);
                            }
                        }
                    }
                }
                if host_id == LOCAL_HOST_ID {
                    self.refresh_open_settings_modals(contexts);
                }
            }

            RuntimeEvent::ServerVersionLoaded { host_id, version } => {
                if let Some(host) = self.workspace.host_mut(&host_id) {
                    host.server_version = Some(version);
                }
                if host_id == LOCAL_HOST_ID {
                    self.refresh_open_settings_modals(contexts);
                }
            }

            RuntimeEvent::ServerLifecycleFinished {
                host_id,
                action,
                result,
            } => {
                match result {
                    Ok(msg) => {
                        if host_id == LOCAL_HOST_ID {
                            self.server_action = AsyncActionState::Idle;
                        }
                        let title = match action.as_str() {
                            "stop" => "Rex server stopped",
                            "start" => "Rex server started",
                            "restart" => "Rex server restarted",
                            "reload_config" => "Rex config reloaded",
                            _ => "Rex server updated",
                        };
                        self.push_toast_on_window(
                            contexts,
                            pref_idx,
                            ToastSeverity::Success,
                            title,
                            msg,
                        );
                    }
                    Err(err) => {
                        if host_id == LOCAL_HOST_ID {
                            self.server_action = AsyncActionState::Failed(err.clone());
                        }
                        self.push_toast_on_window(
                            contexts,
                            pref_idx,
                            ToastSeverity::Warning,
                            format!("Rex server {action} failed"),
                            err,
                        );
                    }
                }
                if host_id == LOCAL_HOST_ID {
                    self.refresh_open_settings_modals(contexts);
                }
            }

            RuntimeEvent::TailscaleActionFinished {
                host_id,
                action,
                result,
            } => {
                match result {
                    Ok(ts) => {
                        let auth_url_to_open = if action == "login" && !self.read_only {
                            ts.auth_url.clone().filter(|u| !u.trim().is_empty())
                        } else {
                            None
                        };
                        if let Some(host) = self.workspace.host_mut(&host_id) {
                            host.tailscale_status = Some(ts);
                        }
                        if host_id == LOCAL_HOST_ID {
                            self.tailscale_action = AsyncActionState::Idle;
                        }
                        if let Some(url) = auth_url_to_open {
                            if let Err(err) = open::that_detached(&url) {
                                self.push_toast_on_window(
                                    contexts,
                                    pref_idx,
                                    ToastSeverity::Warning,
                                    "Could not open browser",
                                    format!("{url} ({err})"),
                                );
                            } else {
                                self.push_toast_on_window(
                                    contexts,
                                    pref_idx,
                                    ToastSeverity::Info,
                                    "Opened Tailscale sign-in",
                                    url,
                                );
                            }
                        }
                    }
                    Err(err) => {
                        if host_id == LOCAL_HOST_ID {
                            self.tailscale_action = AsyncActionState::Failed(err.clone());
                        }
                        self.push_toast_on_window(
                            contexts,
                            pref_idx,
                            ToastSeverity::Warning,
                            format!("Tailscale {action} failed"),
                            err,
                        );
                    }
                }
                if host_id == LOCAL_HOST_ID {
                    self.refresh_open_settings_modals(contexts);
                }
            }
        }
    }

    fn ingest_or_stage_remote_html(
        &mut self,
        host_id: &str,
        pending: &PendingRemoteViewerDownload,
        remote_path: String,
        local_path: PathBuf,
    ) {
        if crate::html_renderer::is_html_path(&local_path, &remote_path)
            && let Some(block_key) = pending.source_block.clone()
            && let Ok(html_bytes) = std::fs::read(&local_path)
        {
            let html_text = String::from_utf8_lossy(&html_bytes);
            let asset_refs = crate::html_renderer::extract_html_local_asset_refs(&html_text);
            if !asset_refs.is_empty() {
                let remote_parent = remote_path
                    .rsplit_once('/')
                    .map(|(dir, _)| dir)
                    .unwrap_or("");
                let bundle_root = crate::media_viewer::viewer_remote_cache_dir()
                    .join("html-bundles")
                    .join(format!("tab-{}-gen-{}", pending.tab_id, pending.load_gen));
                let html_name = Path::new(&remote_path)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("index.html");
                let bundle_html_path = bundle_root.join(html_name);
                if std::fs::create_dir_all(&bundle_root).is_ok()
                    && std::fs::copy(&local_path, &bundle_html_path).is_ok()
                {
                    let mut remaining = 0usize;
                    for rel_path in asset_refs {
                        let asset_remote = if remote_parent.is_empty() {
                            rel_path.clone()
                        } else {
                            format!("{remote_parent}/{rel_path}")
                        };
                        let if_none_match = self
                            .downloaded_file_cache
                            .get(&(host_id.to_owned(), asset_remote.clone()))
                            .and_then(|(p, ver)| p.exists().then(|| ver.clone()).flatten());
                        let transfer_id = format!("viewer-html-asset-{}", self.next_transfer_id);
                        self.next_transfer_id = self.next_transfer_id.saturating_add(1);
                        self.win.pending_viewer_downloads.insert(
                            transfer_id.clone(),
                            PendingRemoteViewerDownload {
                                tab_id: pending.tab_id,
                                load_gen: pending.load_gen,
                                remote_path: asset_remote.clone(),
                                kind: MediaKind::Auto,
                                source_block: Some(block_key.clone()),
                                html_asset_rel_path: Some(rel_path),
                            },
                        );
                        self.send_command(HostCommand::DownloadFile {
                            host_id: block_key.host_id.clone(),
                            session_id: block_key.session_id.clone(),
                            block_id: block_key.block_id.clone(),
                            transfer_id,
                            remote_path: asset_remote,
                            cache_dir: crate::media_viewer::viewer_remote_cache_dir(),
                            if_none_match,
                            max_bytes: None,
                        });
                        remaining += 1;
                    }
                    if remaining > 0 {
                        self.win.pending_html_bundles.insert(
                            pending.tab_id,
                            PendingRemoteHtmlBundle {
                                load_gen: pending.load_gen,
                                remote_path,
                                bundle_root,
                                bundle_html_path,
                                kind: pending.kind,
                                remaining_assets: remaining,
                            },
                        );
                        return;
                    }
                }
            }
        }
        self.win
            .viewer_tab_load_gens
            .insert(pending.tab_id, pending.load_gen);
        self.win.media_backend.ingest_remote_file(
            pending.tab_id,
            remote_path,
            local_path,
            pending.kind,
        );
    }

    fn apply_remote_html_asset_download(
        &mut self,
        host_id: String,
        pending: PendingRemoteViewerDownload,
        rel_path: String,
        result: Result<DownloadResult, String>,
    ) {
        let local_asset = match result {
            Ok(DownloadResult::Downloaded {
                remote_path,
                local_path,
                version,
                ..
            }) => {
                self.downloaded_file_cache
                    .insert((host_id, remote_path), (local_path.clone(), version));
                Some(local_path)
            }
            Ok(DownloadResult::NotModified { remote_path, .. }) => self
                .downloaded_file_cache
                .get(&(host_id, remote_path))
                .map(|(p, _)| p.clone())
                .filter(|p| p.exists()),
            Err(_) => None,
        };

        let finish_bundle = if let Some(bundle) =
            self.win.pending_html_bundles.get_mut(&pending.tab_id)
            && bundle.load_gen == pending.load_gen
        {
            if let Some(src_path) = local_asset {
                let dst = bundle.bundle_root.join(&rel_path);
                if let Some(parent) = dst.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = std::fs::copy(&src_path, &dst);
            }
            bundle.remaining_assets = bundle.remaining_assets.saturating_sub(1);
            bundle.remaining_assets == 0
        } else {
            false
        };

        if finish_bundle && let Some(bundle) = self.win.pending_html_bundles.remove(&pending.tab_id)
        {
            self.win
                .viewer_tab_load_gens
                .insert(pending.tab_id, bundle.load_gen);
            self.win.media_backend.ingest_remote_file(
                pending.tab_id,
                bundle.remote_path,
                bundle.bundle_html_path,
                bundle.kind,
            );
        }
    }

    pub(super) fn apply_viewer_download_result(
        &mut self,
        host_id: String,
        pending: PendingRemoteViewerDownload,
        result: Result<DownloadResult, String>,
    ) {
        let Some(tab) = self.ui.viewer.tab_by_id(pending.tab_id) else {
            return;
        };
        if tab.load_gen() != pending.load_gen {
            return;
        }
        if let Some(rel_path) = pending.html_asset_rel_path.clone() {
            self.apply_remote_html_asset_download(host_id, pending, rel_path, result);
            return;
        }
        match result {
            Ok(DownloadResult::Downloaded {
                remote_path,
                local_path,
                version,
                ..
            }) => {
                self.downloaded_file_cache.insert(
                    (host_id.clone(), remote_path.clone()),
                    (local_path.clone(), version),
                );
                self.ingest_or_stage_remote_html(&host_id, &pending, remote_path, local_path);
            }
            Ok(DownloadResult::NotModified { remote_path, .. }) => {
                if let Some((cached_path, _)) = self
                    .downloaded_file_cache
                    .get(&(host_id.clone(), remote_path.clone()))
                    .cloned()
                    && cached_path.exists()
                {
                    self.ingest_or_stage_remote_html(&host_id, &pending, remote_path, cached_path);
                } else {
                    self.ui.viewer.set_tab_error_for_gen(
                        pending.tab_id,
                        pending.load_gen,
                        format!("Cached remote file missing for {}", pending.remote_path),
                    );
                }
            }
            Err(err) => {
                if self.ui.viewer.set_tab_error_for_gen(
                    pending.tab_id,
                    pending.load_gen,
                    err.clone(),
                ) {
                    self.push_toast(ToastSeverity::Error, "Download failed", err);
                }
            }
        }
    }

    fn apply_dir_listed_result(
        &mut self,
        request_id: u64,
        result: Result<rex_proto::types::TerminalListDirResponse, String>,
    ) {
        let ModalCompanion::FilePicker(sess) = &mut self.win.modal_companion else {
            return;
        };
        if sess.request_id != request_id {
            return;
        }
        let purpose = sess.purpose;
        let modal_req_id = sess.modal_request_id;
        match result {
            Ok(resp) => {
                if let Some(err) = list_dir_status_error(resp.status) {
                    if let Some(modal) = &mut self.ui.modal {
                        let _ = modal.set_file_picker_error_for_request(modal_req_id, err);
                    }
                } else {
                    let resolved_dir = if resp.path.is_empty() {
                        sess.current_dir.clone()
                    } else {
                        resp.path.clone()
                    };
                    let entries = file_picker_entries_from_list_dir(&resolved_dir, &resp, purpose);
                    if let Some(modal) = &mut self.ui.modal
                        && modal.set_file_picker_entries_for_request(
                            modal_req_id,
                            resolved_dir.clone(),
                            entries,
                            None,
                        )
                    {
                        sess.current_dir = resolved_dir;
                    }
                }
            }
            Err(err) => {
                if let Some(modal) = &mut self.ui.modal {
                    let _ = modal.set_file_picker_error_for_request(modal_req_id, err);
                }
            }
        }
    }

    fn mark_redraw_all(&mut self, contexts: &mut [&mut WindowContext]) {
        if contexts.is_empty() {
            self.win.needs_redraw = true;
        } else {
            for ctx in contexts {
                ctx.state.needs_redraw = true;
            }
        }
    }

    fn ingest_downloaded_quick_preview_fallback(
        &mut self,
        host_id: &str,
        local_path: PathBuf,
        remote_path: String,
        qp: PendingQuickPreviewDownload,
    ) {
        self.win.viewer_hidden_by_pane_zoom = false;
        let host_label = self
            .workspace
            .host(&qp.key.host_id)
            .map(|h| h.label.clone())
            .unwrap_or_else(|| qp.key.host_id.clone());
        let (tab_id, load_gen) = self.ui.viewer.open_loading_tab_with_gen(
            remote_path.clone(),
            Some(host_label),
            format!("Loading {remote_path}…"),
        );
        if let Some(line) = qp.line {
            self.win.pending_tab_jump_lines.insert(tab_id, (line, qp.col));
        }
        self.win.pending_html_bundles.remove(&tab_id);
        let pending = PendingRemoteViewerDownload {
            tab_id,
            load_gen,
            remote_path: remote_path.clone(),
            kind: Self::media_kind_for_target(Some(qp.kind)),
            source_block: Some(qp.key),
            html_asset_rel_path: None,
        };
        self.ingest_or_stage_remote_html(host_id, &pending, remote_path, local_path);
        self.ui.focus_viewer();
        self.win.force_immediate_resize = true;
        self.win.needs_redraw = true;
    }

    fn open_downloaded_file_in_viewer_on_window(
        &mut self,
        contexts: &mut [&mut WindowContext],
        pref_idx: Option<usize>,
        host_id: &str,
        local_path: PathBuf,
        remote_path: String,
        qp: PendingQuickPreviewDownload,
    ) {
        if let Some(idx) = pref_idx.filter(|&i| i < contexts.len()) {
            self.with_window_context(contexts[idx], |ctrl| {
                ctrl.ingest_downloaded_quick_preview_fallback(host_id, local_path, remote_path, qp);
            });
        } else if !contexts.is_empty() {
            self.with_window_context(contexts[0], |ctrl| {
                ctrl.ingest_downloaded_quick_preview_fallback(host_id, local_path, remote_path, qp);
            });
        } else {
            self.ingest_downloaded_quick_preview_fallback(host_id, local_path, remote_path, qp);
        }
    }

    fn push_toast_on_window(
        &mut self,
        contexts: &mut [&mut WindowContext],
        target_idx: Option<usize>,
        severity: ToastSeverity,
        title: impl Into<String>,
        body: impl Into<String>,
    ) {
        let title = title.into();
        let body = body.into();
        if let Some(idx) = target_idx.filter(|&i| i < contexts.len()) {
            self.with_window_context(contexts[idx], |ctrl| {
                ctrl.push_toast(severity, title, body);
                ctrl.win.needs_redraw = true;
            });
        } else if contexts.is_empty() {
            self.push_toast(severity, title, body);
        }
    }

    fn with_target_window_or_self<R>(
        &mut self,
        contexts: &mut [&mut WindowContext],
        target_idx: Option<usize>,
        f: impl FnOnce(&mut Self) -> R,
    ) -> Option<R> {
        if let Some(idx) = target_idx.filter(|&i| i < contexts.len()) {
            Some(self.with_window_context(contexts[idx], f))
        } else if contexts.is_empty() {
            Some(f(self))
        } else {
            None
        }
    }

    fn remove_closed_block(&mut self, key: &BlockKey, contexts: &mut [&mut WindowContext]) {
        self.pane_store.remove_block(key, None);
        let had_stream = self
            .block_states
            .remove(key)
            .is_some_and(|s| s.stream_state == BlockStreamState::Open);
        self.teardown_tunnels_for_block(key);
        if had_stream {
            self.send_command(HostCommand::CloseBlockStream {
                host_id: key.host_id.clone(),
                session_id: key.session_id.clone(),
                block_id: key.block_id.clone(),
            });
        }
        let wait_after = self
            .command_launch_spec()
            .is_some_and(|c| c.wait_after_command);
        if contexts.is_empty() {
            if self
                .win
                .copy_mode
                .as_ref()
                .is_some_and(|cm| &cm.block_key == key)
            {
                self.win.copy_mode = None;
            }
            if self
                .win
                .terminal_hover
                .as_ref()
                .is_some_and(|h| &h.cell.0 == key)
            {
                self.win.terminal_hover = None;
            }
            if self
                .win
                .context_menu_terminal_target
                .as_ref()
                .is_some_and(|(k, _)| k == key)
            {
                self.win.context_menu_terminal_target = None;
            }
            if self
                .win
                .session_lifecycle
                .ephemeral_session()
                .is_some_and(|sk| sk.host_id == key.host_id && sk.session_id == key.session_id)
                && !wait_after
            {
                self.win.session_lifecycle.request_close();
                if let LaunchMode::EphemeralCommand { phase, .. } = &mut self.launch_mode {
                    *phase = EphemeralSpawnPhase::ExitRequested;
                }
            }
        } else {
            for ctx in contexts.iter_mut() {
                if ctx
                    .state
                    .copy_mode
                    .as_ref()
                    .is_some_and(|cm| &cm.block_key == key)
                {
                    ctx.state.copy_mode = None;
                }
                if ctx
                    .state
                    .terminal_hover
                    .as_ref()
                    .is_some_and(|h| &h.cell.0 == key)
                {
                    ctx.state.terminal_hover = None;
                }
                if ctx
                    .state
                    .context_menu_terminal_target
                    .as_ref()
                    .is_some_and(|(k, _)| k == key)
                {
                    ctx.state.context_menu_terminal_target = None;
                }
                if ctx
                    .state
                    .session_lifecycle
                    .ephemeral_session()
                    .is_some_and(|sk| sk.host_id == key.host_id && sk.session_id == key.session_id)
                    && !wait_after
                {
                    ctx.state.session_lifecycle.request_close();
                }
            }
        }
    }

    fn handle_control_event_multi(
        &mut self,
        host_id: &str,
        event: ServerEvent,
        contexts: &mut [&mut WindowContext],
        pref_idx: Option<usize>,
        now: Instant,
    ) {
        match event {
            ServerEvent::SessionCreated { session } => {
                let new_sid = session.session_id.clone();
                if let Some(host) = self.workspace.host_mut(host_id) {
                    host.on_session_created(session);
                }
                let no_active = if contexts.is_empty() {
                    self.workspace.active_session.is_none()
                } else {
                    contexts.iter().all(|c| c.active_session.is_none())
                };
                if no_active && self.command_launch_spec().is_none() {
                    let target_idx = if contexts.is_empty() {
                        None
                    } else {
                        contexts
                            .iter()
                            .position(|c| c.active_session.is_none())
                            .or(pref_idx)
                    };
                    self.with_target_window_or_self(contexts, target_idx, |ctrl| {
                        ctrl.activate_session(
                            SessionKey::new(host_id.to_owned(), new_sid),
                            &HashMap::new(),
                        );
                    });
                }
            }
            ServerEvent::SessionDestroyed { session_id } => {
                self.cleanup_removed_session_multi(host_id, &session_id, contexts);
            }
            ServerEvent::SessionMoved {
                session_id,
                before_session_id,
            } => {
                if let Some(host) = self.workspace.host_mut(host_id) {
                    host.on_session_moved(&session_id, before_session_id.as_deref());
                }
            }
            ServerEvent::KeymapChanged { generation, hash } => {
                if keymap_changed_needs_refresh(&self.actions, generation, &hash) {
                    self.send_command(HostCommand::RefreshKeymap {
                        host_id: host_id.to_owned(),
                        request: build_proto_keymap_request(&self.actions),
                    });
                }
            }
            ServerEvent::SessionEvent {
                session_id,
                event: sess_ev,
            } => {
                if let SessionEvent::BlockClosed { ref block_id } = sess_ev {
                    let key = BlockKey::new(host_id, &session_id, block_id);
                    if let Some(phase) = self.block_transfers.get_mut(&key) {
                        *phase = BlockTransferPhase::SourceClosedInFlight;
                    } else {
                        self.remove_closed_block(&key, contexts);
                    }
                }
                if let SessionEvent::BlockEvent(ref blk_ev) = sess_ev {
                    let key = BlockKey::new(host_id, &session_id, &blk_ev.block_id);
                    self.block_states
                        .entry(key.clone())
                        .or_default()
                        .last_activity_at = Some(now);
                    if blk_ev.name == "child_exited" {
                        let wait_after = self
                            .command_launch_spec()
                            .is_some_and(|c| c.wait_after_command);
                        if !wait_after {
                            if contexts.is_empty() {
                                if self.win.session_lifecycle.ephemeral_session().is_some_and(
                                    |sk| sk.host_id == host_id && sk.session_id == session_id,
                                ) {
                                    self.win.session_lifecycle.request_close();
                                    if let LaunchMode::EphemeralCommand { phase, .. } =
                                        &mut self.launch_mode
                                    {
                                        *phase = EphemeralSpawnPhase::ExitRequested;
                                    }
                                }
                            } else {
                                for ctx in contexts.iter_mut() {
                                    if ctx.state.session_lifecycle.ephemeral_session().is_some_and(
                                        |sk| sk.host_id == host_id && sk.session_id == session_id,
                                    ) {
                                        ctx.state.session_lifecycle.request_close();
                                    }
                                }
                            }
                        }
                    } else if blk_ev.name == "clipboard_written" {
                        self.handle_clipboard_written_block_event(&key, &blk_ev.payload, now);
                    } else if blk_ev.name == "ports_changed"
                        && let Ok(resp) =
                            serde_json::from_value::<TerminalPortsResponse>(blk_ev.payload.clone())
                        && resp.truncated.unwrap_or(false)
                        && let Some(blob_id) = resp.id
                    {
                        self.send_command(HostCommand::ReadPortsBlob {
                            key: key.clone(),
                            blob_id,
                        });
                    }
                }
                let owner_change = match &sess_ev {
                    SessionEvent::BlockOwnerChanged {
                        block_id, owner, ..
                    } => Some((block_id.clone(), owner.clone())),
                    _ => None,
                };
                let program_status_block_key = match &sess_ev {
                    SessionEvent::BlockEvent(blk_ev) if blk_ev.name == "program_status_changed" => {
                        Some(BlockKey::new(host_id, &session_id, &blk_ev.block_id))
                    }
                    _ => None,
                };
                let program_resume_changed = matches!(
                    &sess_ev,
                    SessionEvent::BlockEvent(blk_ev) if blk_ev.name == "program_resume_changed"
                );
                let needs_view = self
                    .workspace
                    .apply_session_event(host_id, &session_id, &sess_ev);
                if program_resume_changed && host_id == LOCAL_HOST_ID {
                    self.refresh_open_settings_modals(contexts);
                }
                if let Some(ps_key) = program_status_block_key
                    && let Some(blk) = self.workspace.block(&ps_key)
                {
                    let records: Vec<tr3x_bridge::ProgramStatusRecord> = blk
                        .program_statuses
                        .iter()
                        .map(|r| program_status_from_proto(r, false))
                        .collect();
                    if let Some(rolled) = rollup_records(&records) {
                        let st = map_tr3x_state_to_vt(rolled.state);
                        let muted = self.settings.is_muted(
                            &ps_key.host_id,
                            &ps_key.session_id,
                            &ps_key.block_id,
                        );
                        self.maybe_trigger_osc7501_chime(&ps_key, st, muted, now);
                    }
                }
                if let Some((block_id, new_owner)) = owner_change {
                    let key = BlockKey::new(host_id, &session_id, &block_id);
                    let my_client_id = self
                        .workspace
                        .host(host_id)
                        .and_then(HostEntry::client_id)
                        .map(str::to_owned);
                    if contexts.is_empty() {
                        let is_visible = self.win.visible_pane_keys.contains(&key)
                            || self.focused_block_key().as_ref() == Some(&key);
                        if is_visible {
                            self.apply_owner_change_for_visible(
                                &key,
                                my_client_id.as_deref(),
                                new_owner.as_deref(),
                            );
                        }
                    } else {
                        for ctx in contexts.iter_mut() {
                            let is_visible = ctx.state.visible_pane_keys.contains(&key)
                                || focused_block_key_for_ctx(&self.workspace, ctx).as_ref()
                                    == Some(&key);
                            if is_visible {
                                self.with_window_context(ctx, |ctrl| {
                                    ctrl.apply_owner_change_for_visible(
                                        &key,
                                        my_client_id.as_deref(),
                                        new_owner.as_deref(),
                                    );
                                });
                            }
                        }
                    }
                }
                if needs_view {
                    self.send_command(HostCommand::FetchView {
                        host_id: host_id.to_owned(),
                        session_id,
                    });
                }
            }
            ServerEvent::TailscaleStatusChanged(ts) => {
                if let Some(host) = self.workspace.host_mut(host_id) {
                    host.tailscale_status = Some(ts);
                }
                if host_id == LOCAL_HOST_ID {
                    self.tailscale_action = AsyncActionState::Idle;
                    self.refresh_open_settings_modals(contexts);
                }
            }
            ServerEvent::EventDropped { .. } => {
                if let Some(host) = self.workspace.host_mut(host_id) {
                    host.dropped_events_count = host.dropped_events_count.saturating_add(1);
                }
            }
            _ => {}
        }
    }

    fn apply_owner_change_for_visible(
        &mut self,
        key: &BlockKey,
        my_client_id: Option<&str>,
        new_owner: Option<&str>,
    ) {
        if my_client_id.is_some() && new_owner == my_client_id {
            // Ownership just transferred to us: immediately reconcile grid size & theme!
            self.workspace.invalidate_sent_resize(key);
            self.win.force_immediate_resize = true;
            if !self.read_only {
                self.send_command(HostCommand::SetTheme {
                    host_id: key.host_id.clone(),
                    session_id: key.session_id.clone(),
                    block_id: key.block_id.clone(),
                    args: theme_palette_to_rex_args(&self.theme.palette),
                });
            }
        } else if new_owner.is_none() && !self.read_only {
            // Another window closed/disowned this visible block: immediately reclaim!
            self.workspace.invalidate_sent_resize(key);
            self.win.force_immediate_resize = true;
            let trigger = if self.win.window_focused {
                OwnershipTrigger::ExplicitInteractOrFit
            } else {
                OwnershipTrigger::AttachOrView
            };
            self.maybe_claim_ownership(key, trigger);
        }
    }

    fn handle_data_stream_event_multi(
        &mut self,
        event: DataStreamEvent,
        contexts: &mut [&mut WindowContext],
        now: Instant,
    ) {
        let key = BlockKey::new(
            event.host_id.clone(),
            event.session_id.clone(),
            event.block_id.clone(),
        );
        let sk = SessionKey::new(key.host_id.clone(), key.session_id.clone());
        let stream_is_live = match self.block_transfers.get(&key).copied() {
            Some(BlockTransferPhase::InFlight) => true,
            Some(BlockTransferPhase::SourceClosedInFlight) => self.pane_store.contains(&key),
            None => self.workspace.block(&key).is_some(),
        };
        if !stream_is_live
            && !matches!(
                event.kind,
                DataStreamEventKind::Closed { .. } | DataStreamEventKind::Error { .. }
            )
        {
            self.mark_stream_closed(&key);
            return;
        }
        if stream_is_live
            && matches!(
                event.kind,
                DataStreamEventKind::LiveVtChunk { .. } | DataStreamEventKind::SnapshotChunk { .. }
            )
        {
            self.block_states
                .entry(key.clone())
                .or_default()
                .last_activity_at = Some(now);
        }

        match self.pane_store.handle_data_stream_event_if_live(
            event,
            &mut self.workspace,
            stream_is_live,
        ) {
            Ok(outcome) => {
                let has_important_event = !outcome.terminal_events.is_empty()
                    || outcome.became_ready
                    || outcome.stream_closed.is_some()
                    || outcome.rex_apc.is_some()
                    || outcome.stream_error.is_some();
                if contexts.is_empty() {
                    let is_visible = self.win.visible_pane_keys.is_empty()
                        || self.win.visible_pane_keys.contains(&key);
                    if is_visible || has_important_event {
                        self.win.needs_redraw = true;
                    }
                } else {
                    for ctx in contexts.iter_mut() {
                        let is_visible = ctx.state.visible_pane_keys.is_empty()
                            || ctx.state.visible_pane_keys.contains(&key);
                        if is_visible
                            || (has_important_event
                                && (ctx.active_session.as_ref() == Some(&sk)
                                    || ctx.state.visible_pane_keys.is_empty()))
                        {
                            ctx.state.needs_redraw = true;
                        }
                    }
                }
                if let Some(resize_args) = outcome.pending_resize
                    && !self.read_only
                {
                    // Request only (see `flush_ready_resizes`): never steal from another device.
                    self.maybe_claim_ownership(&key, OwnershipTrigger::AttachOrView);
                    self.send_command(HostCommand::TerminalResize {
                        host_id: key.host_id.clone(),
                        session_id: key.session_id.clone(),
                        block_id: key.block_id.clone(),
                        args: resize_args,
                    });
                }
                if let Some(vt_engine::RexControlApc::Theme {
                    background, scheme, ..
                }) = outcome.rex_apc.as_ref()
                {
                    let apc_is_dark = match scheme.as_deref() {
                        Some(s) if s.eq_ignore_ascii_case("light") => Some(false),
                        Some(s) if s.eq_ignore_ascii_case("dark") => Some(true),
                        _ => background
                            .as_deref()
                            .and_then(|hex| omarchy_theme::Rgb::from_hex(hex).ok())
                            .map(|rgb| rgb.relative_luminance() < 0.25),
                    };
                    if self.read_only
                        || apc_is_dark.is_some_and(|dark| dark != self.theme.is_dark())
                    {
                        let _ = self.pane_store.apply_theme_all(&self.theme.palette);
                    }
                }
                if let Some(vt_engine::RexControlApc::ChildExited { .. }) = outcome.rex_apc.as_ref()
                    && self
                        .command_launch_spec()
                        .is_none_or(|c| !c.wait_after_command)
                {
                    if contexts.is_empty() {
                        if self.win.session_lifecycle.ephemeral_session() == Some(&sk) {
                            self.win.session_lifecycle.request_close();
                            if let LaunchMode::EphemeralCommand { phase, .. } =
                                &mut self.launch_mode
                            {
                                *phase = EphemeralSpawnPhase::ExitRequested;
                            }
                        }
                    } else {
                        for ctx in contexts.iter_mut() {
                            if ctx.state.session_lifecycle.ephemeral_session() == Some(&sk) {
                                ctx.state.session_lifecycle.request_close();
                            }
                        }
                    }
                }
                if outcome.became_ready && self.read_only {
                    let _ = self.pane_store.apply_theme_all(&self.theme.palette);
                }
                if !outcome.terminal_events.is_empty() {
                    let is_focused_anywhere = if contexts.is_empty() {
                        self.win.window_focused && self.focused_block_key().as_ref() == Some(&key)
                    } else {
                        contexts.iter().any(|c| {
                            c.state.window_focused
                                && focused_block_key_for_ctx(&self.workspace, c).as_ref()
                                    == Some(&key)
                        })
                    };
                    self.handle_terminal_events_with_focus(
                        &key,
                        &outcome.terminal_events,
                        is_focused_anywhere,
                        now,
                    );
                }
                if outcome.dirty || outcome.rex_apc.is_some() {
                    if contexts.is_empty() {
                        if self
                            .win
                            .copy_mode
                            .as_ref()
                            .is_some_and(|cm| cm.block_key == key)
                        {
                            let _ = self.clamp_copy_mode_to_bounds();
                        }
                    } else {
                        for ctx in contexts.iter_mut() {
                            if ctx
                                .state
                                .copy_mode
                                .as_ref()
                                .is_some_and(|cm| cm.block_key == key)
                            {
                                self.with_window_context(ctx, |ctrl| {
                                    let _ = ctrl.clamp_copy_mode_to_bounds();
                                });
                            }
                        }
                    }
                }
                if outcome.stream_closed.is_some() {
                    self.mark_stream_closed(&key);
                }
                if let Some(err) = outcome.stream_error {
                    tracing::warn!(block = %key.block_id, error = %err, "data stream error");
                    // Always transition stream to `ClosedAfterOpen` on stream error (and drop any
                    // non-ready placeholder pane) so a transient failure never permanently wedges
                    // the pane into a black screen!
                    self.mark_stream_closed(&key);
                    if !self.pane_store.is_ready(&key) {
                        self.pane_store.remove_block(&key, None);
                    }
                    self.mark_redraw_all(contexts);
                }
            }
            Err(err) => {
                tracing::warn!(?err, block = %key.block_id, "PaneStore failed to process DataStreamEvent");
            }
        }
    }

    pub(super) fn handle_terminal_events(
        &mut self,
        key: &BlockKey,
        events: &[TerminalEvent],
        now: Instant,
    ) {
        let is_focused_pane =
            self.win.window_focused && self.focused_block_key().as_ref() == Some(key);
        self.handle_terminal_events_with_focus(key, events, is_focused_pane, now);
    }

    fn handle_terminal_events_with_focus(
        &mut self,
        key: &BlockKey,
        events: &[TerminalEvent],
        is_focused_pane: bool,
        now: Instant,
    ) {
        let muted = self
            .settings
            .is_muted(&key.host_id, &key.session_id, &key.block_id);

        for ev in events {
            match ev {
                TerminalEvent::ProgressReport { state, progress } => match state {
                    ProgressState::Remove => {
                        if let Some(entry) = self.block_states.get_mut(key) {
                            entry.osc94 = None;
                        }
                    }
                    ProgressState::Set => {
                        self.block_states.entry(key.clone()).or_default().osc94 =
                            Some(Osc94Progress {
                                state: Osc94State::Normal,
                                percent: progress.unwrap_or(0),
                            });
                    }
                    ProgressState::Error => {
                        self.block_states.entry(key.clone()).or_default().osc94 =
                            Some(Osc94Progress {
                                state: Osc94State::Error,
                                percent: progress.unwrap_or(100),
                            });
                    }
                    ProgressState::Indeterminate => {
                        self.block_states.entry(key.clone()).or_default().osc94 =
                            Some(Osc94Progress {
                                state: Osc94State::Indeterminate,
                                percent: 0,
                            });
                    }
                    ProgressState::Pause => {
                        self.block_states.entry(key.clone()).or_default().osc94 =
                            Some(Osc94Progress {
                                state: Osc94State::Paused,
                                percent: progress.unwrap_or(0),
                            });
                    }
                },
                TerminalEvent::DesktopNotification { title, body } => {
                    if !muted && !is_focused_pane && !self.read_only {
                        let session_label = self
                            .workspace
                            .session(&SessionKey::new(&key.host_id, &key.session_id))
                            .map(|s| s.label.clone())
                            .unwrap_or_else(|| "omarex".to_owned());
                        let formatted_title = if title.is_empty() {
                            session_label
                        } else {
                            format!("{session_label} · {title}")
                        };
                        self.send_command(HostCommand::SendNotification(NotificationRequest::new(
                            NotificationTarget {
                                host: key.host_id.clone(),
                                session_id: key.session_id.clone(),
                                block_id: key.block_id.clone(),
                            },
                            formatted_title,
                            body.clone(),
                            NotificationUrgency::Normal,
                        )));
                    }
                }
                TerminalEvent::ProgramStatus(report) => {
                    self.block_states
                        .entry(key.clone())
                        .or_default()
                        .last_activity_at = Some(now);
                    self.maybe_trigger_osc7501_chime(key, report.state, muted, now);
                    if self.settings.desktop_notifications
                        && matches!(
                            report.state,
                            vt_engine::ProgramStatusState::Blocked
                                | vt_engine::ProgramStatusState::Error
                        )
                        && !muted
                        && !is_focused_pane
                        && !self.read_only
                    {
                        let urgency = if report.state == vt_engine::ProgramStatusState::Error {
                            NotificationUrgency::Critical
                        } else {
                            NotificationUrgency::Normal
                        };
                        let session_label = self
                            .workspace
                            .session(&SessionKey::new(&key.host_id, &key.session_id))
                            .map(|s| s.label.clone())
                            .unwrap_or_else(|| "omarex".to_owned());
                        let headline = if report.title.is_empty() {
                            "Needs attention"
                        } else {
                            report.title.as_str()
                        };
                        self.send_command(HostCommand::SendNotification(NotificationRequest::new(
                            NotificationTarget {
                                host: key.host_id.clone(),
                                session_id: key.session_id.clone(),
                                block_id: key.block_id.clone(),
                            },
                            format!("{session_label} · {headline}"),
                            report.message.clone(),
                            urgency,
                        )));
                    }
                }
                TerminalEvent::ClipboardWrite { entries, .. } => {
                    if self.clipboard_enabled
                        && !self.read_only
                        && let Some(text_entry) =
                            entries.iter().find(|e| e.mime.starts_with("text/"))
                        && let Ok(text) = std::str::from_utf8(&text_entry.data)
                    {
                        self.apply_clipboard_with_dedup(key, text, now);
                    }
                }
                _ => {}
            }
        }
    }

    fn pick_initial_session_id(
        &self,
        host_id: &str,
        server_selected: Option<&str>,
    ) -> Option<String> {
        let host = self.workspace.host(host_id)?;
        // 1. Explicit CLI `--session <name|id>` filter.
        if let Some(pref) = &self.preferred_session_filter
            && let Some(found) = host
                .sessions
                .values()
                .find(|s| s.session_id == *pref || s.label.eq_ignore_ascii_case(pref))
        {
            return Some(found.session_id.clone());
        }
        // 2. Last session the user actively worked in (session continuity).
        if let Some(last) = &self.settings.last_session
            && last.host_id == host_id
            && host.sessions.contains_key(&last.session_id)
        {
            return Some(last.session_id.clone());
        }
        // 3. Normal (non-T3) Rex terminal session first — Rex is a terminal multiplexer first.
        if let Some(normal_sid) = self.find_preferred_terminal_session(host_id, None) {
            return Some(normal_sid);
        }
        // 4. Server-selected session, or fallback to first session (including `T3 Code`).
        if let Some(sel) = server_selected
            && host.sessions.contains_key(sel)
        {
            return Some(sel.to_owned());
        }
        host.session_order.first().cloned()
    }

    pub(super) fn activate_session(
        &mut self,
        target: SessionKey,
        tickets: &HashMap<(String, String), String>,
    ) {
        self.activate_session_with_nav(target, tickets, true);
    }

    pub(super) fn activate_session_with_nav(
        &mut self,
        target: SessionKey,
        tickets: &HashMap<(String, String), String>,
        record_nav: bool,
    ) {
        let plan = self.workspace.select_session(target.clone());
        for evicted in plan.evicted_sessions {
            self.pane_store
                .evict_session(&evicted.host_id, &evicted.session_id, None);
            self.block_states.retain(|k, _| {
                !(k.host_id == evicted.host_id && k.session_id == evicted.session_id)
            });
            self.send_command(HostCommand::EvictSessionStreams {
                host_id: evicted.host_id,
                session_id: evicted.session_id,
                disown: !self.read_only,
            });
        }

        let has_view = self
            .workspace
            .session(&target)
            .is_some_and(|s| s.view.is_some());
        if plan.needs_attach || !has_view {
            self.send_command(HostCommand::SelectSession {
                host_id: target.host_id.clone(),
                session_id: target.session_id.clone(),
            });
        }

        self.settings.last_session = Some(crate::config::SavedSessionRef {
            host_id: target.host_id.clone(),
            session_id: target.session_id.clone(),
        });

        if self.win.copy_mode.as_ref().is_some_and(|cm| {
            cm.block_key.host_id != target.host_id || cm.block_key.session_id != target.session_id
        }) {
            self.win.copy_mode = None;
        }

        let focused = self
            .workspace
            .session(&target)
            .and_then(|s| s.view.as_ref())
            .and_then(active_window_of_view)
            .and_then(primary_block_id_of_window)
            .map(str::to_owned);
        self.ui.on_session_view_changed(focused.clone());
        if record_nav {
            self.win.nav.push(NavEntry {
                host_id: target.host_id.clone(),
                session_id: target.session_id.clone(),
                block_id: focused,
            });
        }
        let has_ticket_for_target = tickets.keys().any(|(sid, _)| sid == &target.session_id);
        if !plan.needs_attach || has_ticket_for_target {
            self.open_active_window_streams(&target, tickets);
        }
    }

    /// Evicts any zombie panes/streams in `sk` that were pruned from `SessionView` (preventing
    /// `TerminalWrite` 404 errors on theme changes and stale data-stream retries).
    fn prune_stale_session_blocks(&mut self, sk: &SessionKey) {
        let Some(live_ids): Option<HashSet<String>> = self
            .workspace
            .session(sk)
            .map(|s| s.blocks.keys().cloned().collect())
        else {
            return;
        };

        let mut stale: Vec<BlockKey> = self
            .pane_store
            .pane_keys()
            .into_iter()
            .filter(|k| {
                k.host_id == sk.host_id
                    && k.session_id == sk.session_id
                    && !live_ids.contains(&k.block_id)
                    && !self.block_transfers.contains_key(k)
            })
            .collect();
        for (k, state) in &self.block_states {
            if state.stream_state == BlockStreamState::Open
                && k.host_id == sk.host_id
                && k.session_id == sk.session_id
                && !live_ids.contains(&k.block_id)
                && !self.block_transfers.contains_key(k)
                && !stale.contains(k)
            {
                stale.push(k.clone());
            }
        }

        for key in stale {
            self.pane_store.remove_block(&key, None);
            let had_stream = self
                .block_states
                .remove(&key)
                .is_some_and(|s| s.stream_state == BlockStreamState::Open);
            if had_stream {
                self.send_command(HostCommand::CloseBlockStream {
                    host_id: key.host_id,
                    session_id: key.session_id,
                    block_id: key.block_id,
                });
            }
        }
    }

    /// Cleans up all local panes, stream tasks, and metadata for a destroyed or missing session.
    fn cleanup_removed_session_multi(
        &mut self,
        host_id: &str,
        session_id: &str,
        contexts: &mut [&mut WindowContext],
    ) {
        self.collapsed_sessions
            .remove(&(host_id.to_owned(), session_id.to_owned()));
        let wait_after = self
            .command_launch_spec()
            .is_some_and(|c| c.wait_after_command);
        if contexts.is_empty() {
            if self
                .win
                .session_lifecycle
                .ephemeral_session()
                .is_some_and(|sk| sk.host_id == host_id && sk.session_id == session_id)
            {
                self.win.session_lifecycle.clear_ephemeral(!wait_after);
                if !wait_after
                    && let LaunchMode::EphemeralCommand { phase, .. } = &mut self.launch_mode
                {
                    *phase = EphemeralSpawnPhase::ExitRequested;
                }
            }
            if self.win.copy_mode.as_ref().is_some_and(|cm| {
                cm.block_key.host_id == host_id && cm.block_key.session_id == session_id
            }) {
                self.win.copy_mode = None;
            }
            if self
                .win
                .terminal_hover
                .as_ref()
                .is_some_and(|h| h.cell.0.host_id == host_id && h.cell.0.session_id == session_id)
            {
                self.win.terminal_hover = None;
            }
            if self
                .win
                .context_menu_terminal_target
                .as_ref()
                .is_some_and(|(k, _)| k.host_id == host_id && k.session_id == session_id)
            {
                self.win.context_menu_terminal_target = None;
            }
            self.win.needs_redraw = true;
        } else {
            for ctx in contexts.iter_mut() {
                if ctx
                    .state
                    .session_lifecycle
                    .ephemeral_session()
                    .is_some_and(|sk| sk.host_id == host_id && sk.session_id == session_id)
                {
                    ctx.state.session_lifecycle.clear_ephemeral(!wait_after);
                }
                if ctx.state.copy_mode.as_ref().is_some_and(|cm| {
                    cm.block_key.host_id == host_id && cm.block_key.session_id == session_id
                }) {
                    ctx.state.copy_mode = None;
                }
                if ctx.state.terminal_hover.as_ref().is_some_and(|h| {
                    h.cell.0.host_id == host_id && h.cell.0.session_id == session_id
                }) {
                    ctx.state.terminal_hover = None;
                }
                if ctx
                    .state
                    .context_menu_terminal_target
                    .as_ref()
                    .is_some_and(|(k, _)| k.host_id == host_id && k.session_id == session_id)
                {
                    ctx.state.context_menu_terminal_target = None;
                }
                if ctx
                    .active_session
                    .as_ref()
                    .is_some_and(|sk| sk.host_id == host_id && sk.session_id == session_id)
                {
                    ctx.active_session = None;
                }
                ctx.state.needs_redraw = true;
            }
        }
        let had_streams = self.block_states.iter().any(|(k, s)| {
            k.host_id == host_id
                && k.session_id == session_id
                && s.stream_state == BlockStreamState::Open
        });
        self.pane_store.evict_session(host_id, session_id, None);
        self.block_states
            .retain(|k, _| !(k.host_id == host_id && k.session_id == session_id));
        self.block_transfers
            .retain(|k, _| !(k.host_id == host_id && k.session_id == session_id));
        self.teardown_tunnels_for_session(host_id, session_id);
        if had_streams {
            self.send_command(HostCommand::EvictSessionStreams {
                host_id: host_id.to_owned(),
                session_id: session_id.to_owned(),
                disown: false,
            });
        }
        self.workspace.on_session_destroyed(host_id, session_id);
    }

    /// Reconciles the current window's active session after `BootstrapReady` (especially after a
    /// Rex server restart or long disconnect where pane data streams expired and non-default
    /// sessions were not included in `bootstrap.selected_session`).
    fn reconcile_active_session_after_bootstrap(
        &mut self,
        host_id: &str,
        updated_set: &HashSet<SessionKey>,
        tickets: &HashMap<(String, String), String>,
        server_selected: Option<&str>,
        server_restarted: bool,
    ) {
        let Some(sk) = self.workspace.active_session.clone() else {
            return;
        };
        if sk.host_id != host_id {
            return;
        }
        if self.workspace.session(&sk).is_some() {
            if updated_set.contains(&sk) {
                if let Some(sess) = self.workspace.session_mut(&sk) {
                    sess.warmth = SessionWarmth::Active;
                }
                let focused = self
                    .workspace
                    .session(&sk)
                    .and_then(|s| s.view.as_ref())
                    .and_then(active_window_of_view)
                    .and_then(primary_block_id_of_window)
                    .map(str::to_owned);
                self.ui.on_session_view_changed(focused.clone());
                self.open_active_window_streams(&sk, tickets);
                self.maybe_hydrate_session_metadata(&sk);
                if server_restarted {
                    self.win.force_immediate_resize = true;
                    if let Some(bid) = focused {
                        self.maybe_claim_ownership(
                            &BlockKey::new(sk.host_id, sk.session_id, bid),
                            OwnershipTrigger::AttachOrView,
                        );
                    }
                }
            } else {
                // Non-default session still exists on the restarted server, but wasn't returned
                // inside `bootstrap.selected_session`: re-attach it immediately so its view and
                // pane streams recover without requiring manual session switching!
                if let Some(sess) = self.workspace.session_mut(&sk) {
                    sess.warmth = SessionWarmth::Active;
                }
                self.send_command(HostCommand::SelectSession {
                    host_id: sk.host_id,
                    session_id: sk.session_id,
                });
            }
        } else {
            // Session no longer exists (e.g., server restarted with `--discard` or `--restore=false`).
            self.workspace.active_session = None;
            if let Some(chosen_sess) = self.pick_initial_session_id(host_id, server_selected) {
                let fallback = SessionKey::new(host_id.to_owned(), chosen_sess);
                self.activate_session(fallback.clone(), tickets);
                self.maybe_hydrate_session_metadata(&fallback);
            }
        }
    }

    pub(super) fn open_active_window_streams(
        &mut self,
        sk: &SessionKey,
        tickets: &HashMap<(String, String), String>,
    ) {
        let block_ids: Vec<String> = self
            .workspace
            .session(sk)
            .and_then(|s| s.view.as_ref())
            .and_then(active_window_of_view)
            .map(|win| {
                win.layers
                    .iter()
                    .flat_map(|l| l.blocks.iter())
                    .filter_map(|b| b.block_id.clone())
                    .collect()
            })
            .unwrap_or_default();

        for block_id in block_ids {
            let key = BlockKey::new(sk.host_id.clone(), sk.session_id.clone(), block_id.clone());
            if self.mark_stream_open(&key) {
                let ticket = tickets
                    .get(&(sk.session_id.clone(), block_id.clone()))
                    .cloned();
                self.send_command(HostCommand::OpenBlockStream {
                    host_id: key.host_id,
                    session_id: key.session_id,
                    block_id: key.block_id,
                    ticket,
                });
            }
        }
    }

    fn maybe_hydrate_session_metadata(&mut self, sk: &SessionKey) {
        let Some(sess) = self.workspace.session(sk) else {
            return;
        };
        let mut to_hydrate = Vec::new();
        for block_id in sess.all_block_ids() {
            let key = BlockKey::new(sk.host_id.clone(), sk.session_id.clone(), block_id.clone());
            let entry = self.block_states.entry(key).or_default();
            if !entry.metadata_hydrated {
                entry.metadata_hydrated = true;
                to_hydrate.push(block_id);
            }
        }
        if !to_hydrate.is_empty() {
            self.send_command(HostCommand::HydrateSessionMetadata {
                host_id: sk.host_id.clone(),
                session_id: sk.session_id.clone(),
                block_ids: to_hydrate,
            });
        }
    }

    #[track_caller]
    pub(super) fn maybe_claim_ownership(&mut self, key: &BlockKey, trigger: OwnershipTrigger) {
        if self.read_only {
            return;
        }
        if let OwnershipDecision::Own { mode } = self.workspace.decide_ownership(key, trigger) {
            tracing::debug!(
                target: "omarex::ownership",
                block = %key.block_id,
                ?mode,
                ?trigger,
                caller = %std::panic::Location::caller(),
                window_focused = self.win.window_focused,
                "claiming block ownership"
            );
            self.send_command(HostCommand::OwnBlock {
                host_id: key.host_id.clone(),
                session_id: key.session_id.clone(),
                block_ids: Some(vec![key.block_id.clone()]),
                mode,
            });
        }
    }

    /// Local pointer activity over a pane (motion, wheel, click) means the user is at this
    /// device now: take the block back from another device, like Rex.app does on hover.
    /// Without this, a block last used on the Mac keeps the Mac's grid size here until the
    /// next keypress. Throttled to one `Take` per block per [`POINTER_TAKE_THROTTLE`] so a
    /// stream of motion events never floods the server while the owner change is in flight.
    #[track_caller]
    pub(super) fn reclaim_on_pointer_activity(&mut self, key: &BlockKey, now: Instant) {
        if self.read_only {
            return;
        }
        if self.win.last_pointer_take.as_ref().is_some_and(|(k, t)| {
            k == key && now.saturating_duration_since(*t) < POINTER_TAKE_THROTTLE
        }) {
            return;
        }
        if matches!(
            self.workspace
                .decide_ownership(key, OwnershipTrigger::ExplicitInteractOrFit),
            OwnershipDecision::Own { .. }
        ) {
            self.win.last_pointer_take = Some((key.clone(), now));
            self.maybe_claim_ownership(key, OwnershipTrigger::ExplicitInteractOrFit);
        }
    }

    pub(super) fn push_theme_to_owned_blocks(&mut self) {
        if let Some(sk) = self.workspace.active_session.clone() {
            self.push_theme_to_owned_blocks_for_session(&sk);
        }
    }

    fn push_theme_to_owned_blocks_for_session(&mut self, sk: &SessionKey) {
        let args = theme_palette_to_rex_args(&self.theme.palette);
        let client_id = self
            .workspace
            .host(&sk.host_id)
            .and_then(HostEntry::client_id)
            .map(str::to_owned);
        let targets: Vec<String> = self
            .workspace
            .session(sk)
            .map(|s| {
                s.blocks
                    .iter()
                    .filter(|&(_, b)| {
                        b.owner.is_none() || (client_id.is_some() && b.owner == client_id)
                    })
                    .map(|(id, _)| id.clone())
                    .collect()
            })
            .unwrap_or_default();

        for block_id in targets {
            self.send_command(HostCommand::SetTheme {
                host_id: sk.host_id.clone(),
                session_id: sk.session_id.clone(),
                block_id,
                args: args.clone(),
            });
        }
    }

    fn focus_target_block(&mut self, target: &NotificationTarget) {
        self.set_session_collapsed(&target.host, &target.session_id, false);
        let sk = SessionKey::new(target.host.clone(), target.session_id.clone());
        self.activate_session(sk, &HashMap::new());
        self.send_command(HostCommand::FocusBlock {
            host_id: target.host.clone(),
            session_id: target.session_id.clone(),
            block_id: target.block_id.clone(),
        });
        self.ui.focus.focus_terminal(Some(target.block_id.clone()));
        self.win.force_immediate_resize = true;
        let key = BlockKey::new(&target.host, &target.session_id, &target.block_id);
        self.workspace.clear_bell(&key);
        self.maybe_claim_ownership(&key, OwnershipTrigger::ExplicitInteractOrFit);
    }

    pub(super) fn apply_clipboard_with_dedup(
        &mut self,
        key: &BlockKey,
        text: &str,
        now: Instant,
    ) -> bool {
        if !self.clipboard_enabled || self.read_only {
            return false;
        }
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        let hash = hasher.finish();
        if let Some((prev_key, prev_hash, prev_at)) = &self.last_clipboard_write
            && prev_key == key
            && *prev_hash == hash
            && now.saturating_duration_since(*prev_at) < Duration::from_millis(250)
        {
            return false;
        }
        self.last_clipboard_write = Some((key.clone(), hash, now));
        set_system_clipboard_text(text);
        true
    }

    pub(super) fn handle_clipboard_written_block_event(
        &mut self,
        key: &BlockKey,
        payload: &serde_json::Value,
        now: Instant,
    ) {
        if !self.clipboard_enabled || self.read_only {
            return;
        }
        let Ok(ev) = serde_json::from_value::<ClipboardWrittenEvent>(payload.clone()) else {
            return;
        };
        if let Some(text) = ev.text {
            let _ = self.apply_clipboard_with_dedup(key, &text, now);
        } else if let Some(id) = ev.id {
            let bytes = ev.bytes.unwrap_or(0);
            if bytes > 0 {
                self.send_command(HostCommand::ReadClipboard {
                    key: key.clone(),
                    clipboard_id: id,
                    expected_bytes: bytes,
                });
            }
        }
    }

    pub(super) fn maybe_trigger_osc7501_chime(
        &mut self,
        key: &BlockKey,
        state: ProgramStatusState,
        muted: bool,
        now: Instant,
    ) {
        let prev = self.block_states.get(key).and_then(|s| s.chime);
        if prev.is_some_and(|tracker| tracker.last_state == state) {
            return;
        }
        let kind = match state {
            ProgramStatusState::Done => Some(ChimeKind::Done),
            ProgramStatusState::Blocked | ProgramStatusState::Error => Some(ChimeKind::Attention),
            ProgramStatusState::Idle | ProgramStatusState::Working | ProgramStatusState::Clear => {
                None
            }
        };
        let last_chime_at = prev.and_then(|tracker| tracker.last_chime_at);
        let cooldown_ok = last_chime_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(2));
        let should_play = kind.is_some()
            && !self.read_only
            && self.settings.chime_enabled
            && !muted
            && cooldown_ok;

        if should_play && let Some(chime) = kind {
            self.block_states.entry(key.clone()).or_default().chime = Some(ChimeTracker {
                last_state: state,
                last_chime_at: Some(now),
            });
            self.chime_dispatcher.play(chime);
        } else {
            self.block_states.entry(key.clone()).or_default().chime = Some(ChimeTracker {
                last_state: state,
                last_chime_at,
            });
        }
    }

    fn teardown_tunnels_matching(&mut self, predicate: impl Fn(&ActiveTunnel) -> bool) {
        let mut to_stop = Vec::new();
        self.active_tunnels.retain(|t| {
            if predicate(t) {
                let block_id = t.tunnel_block_id().map(str::to_owned);
                if matches!(t.phase, TunnelPhase::Starting) {
                    self.cancelling_tunnels.insert(
                        t.tunnel_id,
                        (t.source_block.host_id.clone(), t.tunnel_session_id.clone()),
                    );
                }
                to_stop.push((
                    t.source_block.host_id.clone(),
                    t.tunnel_session_id.clone(),
                    block_id,
                    t.tunnel_id,
                ));
                false
            } else {
                true
            }
        });
        for (host_id, session_id, tunnel_block_id, tunnel_id) in to_stop {
            self.send_command(HostCommand::StopPortTunnel {
                host_id,
                session_id,
                tunnel_block_id,
                tunnel_id,
            });
        }
    }

    fn teardown_tunnels_for_block(&mut self, key: &BlockKey) {
        self.teardown_tunnels_matching(|t| &t.source_block == key);
    }

    pub(super) fn teardown_tunnels_for_host(&mut self, host_id: &str) {
        self.teardown_tunnels_matching(|t| t.source_block.host_id == host_id);
    }

    fn teardown_tunnels_for_session(&mut self, host_id: &str, session_id: &str) {
        self.teardown_tunnels_matching(|t| {
            t.source_block.host_id == host_id
                && (t.source_block.session_id == session_id || t.tunnel_session_id == session_id)
        });
    }
}

fn find_window_viewing_session(
    contexts: &[&mut WindowContext],
    sk: &SessionKey,
    preferred_idx: Option<usize>,
) -> Option<usize> {
    if let Some(pidx) = preferred_idx.filter(|&i| i < contexts.len())
        && contexts[pidx].active_session.as_ref() == Some(sk)
    {
        return Some(pidx);
    }
    contexts
        .iter()
        .position(|c| c.active_session.as_ref() == Some(sk))
}

fn focused_block_key_for_ctx(workspace: &WorkspaceState, ctx: &WindowContext) -> Option<BlockKey> {
    let sk = ctx.active_session.as_ref()?;
    if let Some(block_id) = ctx.ui.focus.last_terminal_block() {
        return Some(BlockKey::new(
            sk.host_id.clone(),
            sk.session_id.clone(),
            block_id.to_owned(),
        ));
    }
    let view = workspace.session(sk)?.view.as_ref()?;
    let win = active_window_of_view(view)?;
    let bid = primary_block_id_of_window(win)?;
    Some(BlockKey::new(
        sk.host_id.clone(),
        sk.session_id.clone(),
        bid.to_owned(),
    ))
}

pub(super) fn list_dir_status_error(status: rex_proto::types::ListDirStatus) -> Option<String> {
    match status {
        rex_proto::types::ListDirStatus::Ok => None,
        rex_proto::types::ListDirStatus::Denied => Some("Permission denied".to_owned()),
        rex_proto::types::ListDirStatus::Missing => Some("Directory does not exist".to_owned()),
        rex_proto::types::ListDirStatus::NotDir => Some("Not a directory".to_owned()),
        rex_proto::types::ListDirStatus::Unknown => {
            Some("Directory listing unavailable".to_owned())
        }
    }
}

fn map_tr3x_state_to_vt(s: tr3x_bridge::ProgramState) -> ProgramStatusState {
    match s {
        tr3x_bridge::ProgramState::Blocked => ProgramStatusState::Blocked,
        tr3x_bridge::ProgramState::Error => ProgramStatusState::Error,
        tr3x_bridge::ProgramState::Done => ProgramStatusState::Done,
        tr3x_bridge::ProgramState::Working | tr3x_bridge::ProgramState::Waiting => {
            ProgramStatusState::Working
        }
        tr3x_bridge::ProgramState::Idle => ProgramStatusState::Idle,
    }
}

pub(super) fn file_picker_entries_from_list_dir(
    base_dir: &str,
    resp: &rex_proto::types::TerminalListDirResponse,
    purpose: FilePickerPurpose,
) -> Vec<FilePickerEntry> {
    let base = Path::new(base_dir);
    let mut entries = Vec::with_capacity(resp.entries.len());
    for e in &resp.entries {
        let is_dir = !e.file;
        if purpose == FilePickerPurpose::GoToDirectory && !is_dir {
            continue;
        }
        let full = if base_dir == "/" {
            format!("/{}", e.name)
        } else {
            base.join(&e.name).to_string_lossy().into_owned()
        };
        entries.push(FilePickerEntry {
            name: e.name.clone(),
            path: full,
            is_dir,
            is_symlink: e.symlink,
        });
    }
    entries
}

/// Zero-dependency RFC 3339 timestamp parser (`YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)`),
/// used to convert Rex OSC 7501 `updated_at` strings into exact Unix epoch seconds.
pub(super) fn parse_rfc3339_unix_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 || !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;

    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    // Find timezone suffix (`Z`, `z`, `+HH:MM`, or `-HH:MM`) after optional fractional seconds.
    let mut tz_idx = 19usize;
    if tz_idx < b.len() && b[tz_idx] == b'.' {
        tz_idx += 1;
        while tz_idx < b.len() && b[tz_idx].is_ascii_digit() {
            tz_idx += 1;
        }
    }
    let tz_offset_secs: i64 = if tz_idx >= b.len() || b[tz_idx] == b'Z' || b[tz_idx] == b'z' {
        0
    } else if (b[tz_idx] == b'+' || b[tz_idx] == b'-')
        && tz_idx + 6 <= b.len()
        && b[tz_idx + 1].is_ascii_digit()
        && b[tz_idx + 2].is_ascii_digit()
        && b[tz_idx + 3] == b':'
        && b[tz_idx + 4].is_ascii_digit()
        && b[tz_idx + 5].is_ascii_digit()
    {
        let sign = if b[tz_idx] == b'+' { 1 } else { -1 };
        let tz_h: i64 = s.get(tz_idx + 1..tz_idx + 3)?.parse().ok()?;
        let tz_m: i64 = s.get(tz_idx + 4..tz_idx + 6)?.parse().ok()?;
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    // Howard Hinnant's civil-to-days algorithm (exact Gregorian days since 1970-01-01).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;

    Some(days * 86_400 + hour * 3600 + minute * 60 + second - tz_offset_secs)
}

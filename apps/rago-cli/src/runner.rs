use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{Event, EventStream, MouseEventKind};
use futures::stream::StreamExt;
use rago::{
    Agent, Member, Message, ProviderRegistry, RagoError, RunContext, RunEvent, RunInput,
    SandboxExecSpec, default_os_sandbox,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::onboarding::{WorkspaceTrustStore, apply_setup_completion, test_setup_connectivity};
use crate::state::{HarnessAction, HarnessAppState};
use crate::view::render_harness;

#[derive(Clone)]
pub enum HarnessRuntime {
    Agent(Arc<Agent>),
    Member(Arc<dyn Member>),
}

/// RAII terminal guard restoring raw mode & alternate screen on normal exit, error, or panic.
pub struct TerminalGuard {
    restored: bool,
}

impl TerminalGuard {
    pub fn enter() -> Result<(ratatui::DefaultTerminal, Self), RagoError> {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = ratatui::try_restore();
            prev_hook(info);
        }));
        let terminal = ratatui::try_init().map_err(|e| {
            RagoError::Internal(format!("failed to initialize terminal backend: {e}"))
        })?;
        Ok((terminal, Self { restored: false }))
    }

    pub fn restore_now(&mut self) {
        if !self.restored {
            let _ = ratatui::try_restore();
            self.restored = true;
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore_now();
    }
}

pub struct HarnessRunner {
    runtime: HarnessRuntime,
    providers: ProviderRegistry,
    pub state: HarnessAppState,
    base_ctx: RunContext,
}

impl HarnessRunner {
    pub fn new(runtime: HarnessRuntime, state: HarnessAppState) -> Self {
        Self {
            runtime,
            providers: ProviderRegistry::new(),
            state,
            base_ctx: RunContext::new(),
        }
    }

    pub fn with_providers(mut self, providers: ProviderRegistry) -> Self {
        self.providers = providers;
        self
    }

    pub fn with_context(mut self, ctx: RunContext) -> Self {
        self.base_ctx = ctx;
        self
    }

    pub async fn run_interactive(&mut self) -> Result<(), RagoError> {
        let (mut terminal, mut guard) = TerminalGuard::enter()?;
        let mut input_events = EventStream::new();
        let mut tick_interval = tokio::time::interval(Duration::from_millis(120));
        let (run_tx, mut run_rx) = mpsc::channel::<Result<RunEvent, RagoError>>(128);
        let mut active_cancel: Option<CancellationToken> = None;

        loop {
            terminal
                .draw(|frame| render_harness(frame, &self.state))
                .map_err(|e| RagoError::Internal(format!("terminal draw failed: {e}")))?;

            if self.state.should_quit {
                break;
            }

            tokio::select! {
                _ = tick_interval.tick() => self.state.tick(),
                maybe_term = input_events.next() => {
                    match maybe_term {
                        Some(Ok(Event::Key(key))) => {
                            let action = self.state.handle_key(key);
                            self.dispatch_action(action, &run_tx, &mut active_cancel).await;
                        }
                        Some(Ok(Event::Mouse(mouse))) if self.state.loaded_settings.settings.ui.mouse_scroll => {
                            match mouse.kind {
                                MouseEventKind::ScrollUp => self.state.handle_mouse_scroll(-3),
                                MouseEventKind::ScrollDown => self.state.handle_mouse_scroll(3),
                                _ => {}
                            }
                        }
                        Some(Ok(Event::Resize(_, _))) => {}
                        Some(Err(err)) => self.state.push_system_note(format!("Terminal error: {err}")),
                        None => break,
                        _ => {}
                    }
                }
                Some(evt_res) = run_rx.recv() => {
                    match evt_res {
                        Ok(evt) => {
                            // In `DontAsk` mode, automatically deny HITL prompts without opening a modal!
                            if let RunEvent::ApprovalRequired { ref checkpoint_id, .. } = evt
                                && self.state.effective_policy().auto_deny_prompts
                            {
                                let cp = checkpoint_id.clone();
                                self.state.push_system_note(format!(
                                    "[dont-ask] Automatically denied approval checkpoint `{cp}`."
                                ));
                                self.dispatch_action(
                                    HarnessAction::Approve {
                                        checkpoint_id: cp,
                                        decision: rago::ApprovalDecision::Deny,
                                        feedback: Some("Denied automatically by dont-ask approval policy".to_string()),
                                    },
                                    &run_tx,
                                    &mut active_cancel,
                                ).await;
                                continue;
                            }
                            self.state.apply_run_event(&evt);
                        }
                        Err(err) => {
                            self.state.status.running = false;
                            self.state.push_system_note(format!("⚠ Runtime error: {err}"));
                        }
                    }
                }
            }
        }

        if let Some(cancel) = active_cancel.take() {
            cancel.cancel();
        }
        guard.restore_now();
        Ok(())
    }

    async fn dispatch_action(
        &mut self,
        action: HarnessAction,
        run_tx: &mpsc::Sender<Result<RunEvent, RagoError>>,
        active_cancel: &mut Option<CancellationToken>,
    ) {
        match action {
            HarnessAction::None | HarnessAction::CompactContext(_) => {}
            HarnessAction::Quit | HarnessAction::CancelRun => {
                if let Some(c) = active_cancel.take() {
                    c.cancel();
                }
            }
            HarnessAction::ResetPolicySession => {
                if let HarnessRuntime::Agent(agent) = &self.runtime
                    && let Some(sec) = agent.security()
                {
                    sec.session_cache.clear();
                    self.state
                        .push_system_note("SessionApprovalCache cleared cleanly.");
                }
            }
            HarnessAction::SaveLocalConfig => {
                let target = self.state.workspace_root.join(".rago/config.local.toml");
                match self.state.loaded_settings.save_to_path(&target) {
                    Ok(()) => self.state.push_system_note(format!(
                        "Saved local settings to `{}`.",
                        target.display()
                    )),
                    Err(e) => self
                        .state
                        .push_system_note(format!("⚠ Failed to save config: {e}")),
                }
            }
            HarnessAction::TestSetupConnection => {
                let report = test_setup_connectivity(&self.state.setup_wizard).await;
                self.state.setup_wizard.status_message = Some(report);
            }
            HarnessAction::CompleteSetup(done) => {
                match apply_setup_completion(
                    &done,
                    &mut self.state.loaded_settings,
                    &self.state.workspace_root,
                    None,
                ) {
                    Ok(saved_path) => {
                        if let Ok(idx) = self
                            .state
                            .model_catalog
                            .register_profile(done.profile.clone())
                        {
                            let _ = self.state.model_catalog.select_by_index(idx);
                        }
                        self.state.status.model_label = done.profile.key();
                        if let HarnessRuntime::Agent(agent) = &self.runtime {
                            match self
                                .state
                                .model_catalog
                                .resolve_active_model(&self.providers)
                            {
                                Ok(new_model) => {
                                    let switched =
                                        Arc::new((**agent).clone().with_model(new_model));
                                    self.runtime = HarnessRuntime::Agent(switched);
                                    self.state.push_system_note(format!(
                                        "✓ Setup saved to `{}` and connected live LLM `{}`!",
                                        saved_path.display(),
                                        done.profile.key()
                                    ));
                                }
                                Err(err) => {
                                    self.state.push_system_note(format!(
                                        "✓ Setup saved to `{}` (runtime connect pending credentials: {err})",
                                        saved_path.display()
                                    ));
                                }
                            }
                        }
                    }
                    Err(err) => {
                        self.state
                            .push_system_note(format!("⚠ Failed saving setup: {err}"));
                    }
                }
            }
            HarnessAction::TrustWorkspace { persist } => {
                if persist {
                    let mut store = WorkspaceTrustStore::load(None);
                    match store.trust_workspace(&self.state.workspace_root) {
                        Ok(()) => self.state.push_system_note(format!(
                            "✓ Trusted workspace `{}` (saved to ~/.rago/trusted_workspaces.toml).",
                            self.state.workspace_root.display()
                        )),
                        Err(e) => self.state.push_system_note(format!(
                            "⚠ Workspace trusted for this session only (save failed: {e})."
                        )),
                    }
                }
            }
            HarnessAction::ExportTranscript(path) => {
                let md = self.state.export_markdown();
                match std::fs::write(&path, md) {
                    Ok(()) => self
                        .state
                        .push_system_note(format!("Exported transcript to `{path}`.")),
                    Err(e) => self
                        .state
                        .push_system_note(format!("⚠ Failed to export `{path}`: {e}")),
                }
            }
            HarnessAction::OpenExternalEditor => {
                let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_string());
                self.state.push_system_note(format!(
                    "External editor configured: `{editor}` (suspend TUI integration ready)."
                ));
            }
            HarnessAction::RunInlineShell(cmd) => {
                let policy = self.state.effective_policy();
                if policy.is_read_only {
                    self.state.push_system_note(
                        "⚠ Inline `!shell` blocked in read-only mode (switch with Shift+Tab or /sandbox workspace-write).",
                    );
                    return;
                }
                let sandbox = default_os_sandbox();
                let spec = SandboxExecSpec {
                    command: cmd.clone(),
                    workspace_root: self.state.workspace_root.clone(),
                    cwd: self.state.workspace_root.clone(),
                    extra_env: std::collections::BTreeMap::new(),
                    network_allowed: self.state.loaded_settings.settings.modes.network_access,
                    timeout: Duration::from_secs(15),
                    use_pty: false,
                };
                match sandbox.exec(spec, CancellationToken::new()).await {
                    Ok(out) => {
                        self.state.push_system_note(format!(
                            "! `{cmd}` exited {} (backend: {}):\n{}",
                            out.exit_code,
                            out.backend,
                            out.stdout.trim()
                        ));
                    }
                    Err(e) => self
                        .state
                        .push_system_note(format!("⚠ Sandbox shell error: {e}")),
                }
            }
            HarnessAction::SwitchModel(entry) => {
                if let HarnessRuntime::Agent(agent) = &self.runtime {
                    match self
                        .state
                        .model_catalog
                        .resolve_active_model(&self.providers)
                    {
                        Ok(new_model) => {
                            let switched = Arc::new((**agent).clone().with_model(new_model));
                            self.runtime = HarnessRuntime::Agent(switched);
                        }
                        Err(err) => {
                            self.state.push_system_note(format!(
                                "Saved model profile `{}` (runtime switch pending driver/credentials: {err})",
                                entry.key()
                            ));
                        }
                    }
                }
            }
            HarnessAction::SubmitPrompt {
                prompt,
                attached_files,
                ephemeral_btw,
            } => {
                let mut full_prompt = prompt;
                if !attached_files.is_empty() {
                    let mut ctx_blocks = Vec::new();
                    for f in &attached_files {
                        if let Ok((_, content)) = self
                            .state
                            .file_picker
                            .read_jailed_mention(&f.display_label())
                        {
                            ctx_blocks.push(format!(
                                "<file ref=\"{}\">\n{}\n</file>",
                                f.display_label(),
                                content
                            ));
                        }
                    }
                    if !ctx_blocks.is_empty() {
                        full_prompt = format!("{}\n\n{}", ctx_blocks.join("\n\n"), full_prompt);
                    }
                }

                let wf_hint = self
                    .state
                    .loaded_settings
                    .settings
                    .modes
                    .workflow_mode
                    .system_hint();
                let style_label = self
                    .state
                    .loaded_settings
                    .settings
                    .model
                    .output_style
                    .label();
                full_prompt = format!("[{wf_hint} | output_style={style_label}]\n\n{full_prompt}");

                let cancel = CancellationToken::new();
                *active_cancel = Some(cancel.clone());
                let mut ctx = self.base_ctx.clone();
                ctx.cancel = cancel;
                ctx.session_id = if ephemeral_btw {
                    format!("btw_{}", uuid::Uuid::new_v4())
                } else {
                    self.state.sessions.active_id().to_string()
                };
                let eff = self.state.effective_policy();
                ctx.allowed_capabilities = Some(eff.allowed_capabilities);

                // Include prior conversation turns from the active session (excluding the just-pushed user message)
                // so real LLMs have full multi-turn context while `/btw` stays ephemeral.
                let mut history = Vec::new();
                if !ephemeral_btw && self.state.messages.len() > 1 {
                    let prior = &self.state.messages[..self.state.messages.len() - 1];
                    for entry in prior.iter().rev().take(24).rev() {
                        match entry.role {
                            crate::state::ChatRole::User => {
                                history.push(Message::user(entry.text.clone()));
                            }
                            crate::state::ChatRole::Assistant if !entry.text.trim().is_empty() => {
                                history.push(Message::assistant(entry.text.clone()));
                            }
                            _ => {}
                        }
                    }
                }
                let run_input = RunInput::new(full_prompt).with_history(history);

                let runtime = self.runtime.clone();
                let tx = run_tx.clone();
                self.state.status.running = true;

                tokio::spawn(async move {
                    let stream_res = match runtime {
                        HarnessRuntime::Agent(a) => a.run_stream(ctx, run_input).await,
                        HarnessRuntime::Member(m) => m.run_stream(ctx, run_input).await,
                    };
                    match stream_res {
                        Ok(mut stream) => {
                            while let Some(evt) = stream.next().await {
                                if tx.send(evt).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                        }
                    }
                });
            }
            HarnessAction::Approve {
                checkpoint_id,
                decision,
                feedback,
            } => {
                let HarnessRuntime::Agent(agent) = self.runtime.clone() else {
                    self.state
                        .push_system_note("⚠ HITL resume requires HarnessRuntime::Agent.");
                    return;
                };
                let cancel = CancellationToken::new();
                *active_cancel = Some(cancel.clone());
                let mut ctx = self.base_ctx.clone();
                ctx.cancel = cancel;
                let tx = run_tx.clone();
                self.state.status.running = true;

                tokio::spawn(async move {
                    match agent
                        .resume_stream_with_feedback(ctx, &checkpoint_id, decision, feedback)
                        .await
                    {
                        Ok(mut stream) => {
                            while let Some(evt) = stream.next().await {
                                if tx.send(evt).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err)).await;
                        }
                    }
                });
            }
        }
    }
}

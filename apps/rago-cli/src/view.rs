use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};

use crate::diff::render_diff_lines;
use crate::markdown::render_markdown;
use crate::modes::{EditorKeymap, WorkflowMode};
use crate::onboarding::{SetupField, SetupStep};
use crate::state::{
    ActiveModal, ApprovalModalState, ChatRole, FocusedPane, GaugeLevel, HarnessAppState,
    ToolNodeStatus,
};

/// Pure deterministic renderer for the standalone `apps/rago-cli` Coding-Agent Harness.
pub fn render_harness(frame: &mut Frame, state: &HarnessAppState) {
    let area = frame.area();
    if area.width < 24 || area.height < 8 {
        frame.render_widget(Paragraph::new("Terminal too small for Rago Harness"), area);
        return;
    }

    let popup_height = if state.slash_palette.open {
        u16::try_from(state.slash_palette.matches.len().min(7) + 2).unwrap_or(7)
    } else if state.file_picker.open {
        u16::try_from(state.file_picker.matches.len().min(7) + 2).unwrap_or(7)
    } else {
        0
    };
    let input_lines = u16::try_from(state.composer.text().lines().count().clamp(1, 4)).unwrap_or(1);
    let input_height = input_lines + 2;
    let status_height = if state.loaded_settings.settings.ui.show_statusline {
        1
    } else {
        0
    };

    let outer = Layout::vertical([
        Constraint::Min(6),
        Constraint::Length(popup_height),
        Constraint::Length(input_height),
        Constraint::Length(status_height),
    ]);
    let [main_area, popup_area, input_area, status_area] = area.layout(&outer);

    if state.diff_fullscreen {
        render_diff_pane(frame, state, main_area, true);
    } else if area.width >= 90 {
        let cols = Layout::horizontal([Constraint::Percentage(66), Constraint::Percentage(34)]);
        let [left_area, right_area] = main_area.layout(&cols);
        render_left_column(frame, state, left_area);
        render_inspector_pane(frame, state, right_area);
    } else {
        render_left_column(frame, state, main_area);
    }

    if popup_height > 0 {
        if state.slash_palette.open {
            render_slash_palette(frame, state, popup_area);
        } else if state.file_picker.open {
            render_file_picker(frame, state, popup_area);
        }
    }

    render_input_box(frame, state, input_area);
    if status_height > 0 {
        render_status_bar(frame, state, status_area);
    }

    // Modal Overlays
    if let Some(modal) = &state.approval_modal {
        render_approval_modal(frame, state, modal, area);
    } else if state.model_modal.open {
        render_model_modal(frame, state, area);
    } else {
        match state.active_modal {
            ActiveModal::None => {}
            ActiveModal::Config => render_config_modal(frame, state, area),
            ActiveModal::Permissions => render_permissions_modal(frame, state, area),
            ActiveModal::Sessions => render_sessions_modal(frame, state, area),
            ActiveModal::Rewind => render_rewind_modal(frame, state, area),
            ActiveModal::SetupWizard => render_setup_wizard_modal(frame, state, area),
            ActiveModal::WorkspaceTrust => render_workspace_trust_modal(frame, state, area),
            ActiveModal::ProjectInit => render_project_init_modal(frame, state, area),
        }
    }
}

fn render_left_column(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    if state.active_diff.is_some() && area.height >= 12 {
        let rows = Layout::vertical([Constraint::Percentage(62), Constraint::Percentage(38)]);
        let [conv_area, diff_area] = area.layout(&rows);
        render_conversation_pane(frame, state, conv_area);
        render_diff_pane(frame, state, diff_area, false);
    } else {
        render_conversation_pane(frame, state, area);
    }
}

fn render_conversation_pane(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let border_style = if state.focus == FocusedPane::Conversation {
        state.theme.border_focused
    } else {
        state.theme.border
    };
    let title = format!(
        " {} ─── Session: {} ",
        state.title,
        state.sessions.active_id()
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Span::styled(title, state.theme.title));

    let mut lines: Vec<Line<'static>> = Vec::new();
    if state.messages.is_empty() && state.streaming_buffer.is_empty() {
        lines.push(Line::from(Span::styled(
            "Rago Coding Agent Harness — Type a prompt, `/` (~40 commands), `@file#L1-L30`, `!shell`, `Shift+Tab` (mode), `Esc Esc` (rewind).",
            state.theme.muted,
        )));
    }

    for entry in &state.messages {
        let (label, label_style) = match entry.role {
            ChatRole::User => ("You: ", state.theme.user_label),
            ChatRole::Assistant => ("Rago: ", state.theme.assistant_label),
            ChatRole::System => ("System: ", state.theme.system_text),
            ChatRole::SideNote => ("BTW: ", state.theme.quote),
        };
        if !entry.attached_files.is_empty() {
            lines.push(Line::from(vec![
                Span::styled(label.to_string(), label_style),
                Span::styled(entry.attached_files.join(" "), state.theme.inline_code),
            ]));
        } else {
            lines.push(Line::from(Span::styled(label.to_string(), label_style)));
        }

        if entry.role == ChatRole::Assistant {
            lines.extend(render_markdown(&entry.text, &state.theme));
        } else {
            for l in entry.text.lines() {
                let style = match entry.role {
                    ChatRole::System => state.theme.system_text,
                    ChatRole::SideNote => state.theme.quote,
                    _ => ratatui::style::Style::default(),
                };
                lines.push(Line::from(Span::styled(format!("  {l}"), style)));
            }
        }
        lines.push(Line::from(String::new()));
    }

    if !state.streaming_buffer.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("Rago {} ", state.spinner_glyph()),
            state.theme.assistant_label,
        )));
        lines.extend(render_markdown(&state.streaming_buffer, &state.theme));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((state.conversation_scroll, 0)),
        area,
    );
}

fn render_diff_pane(frame: &mut Frame, state: &HarnessAppState, area: Rect, fullscreen: bool) {
    let border_style = if state.focus == FocusedPane::DiffViewer || fullscreen {
        state.theme.border_focused
    } else {
        state.theme.border
    };
    let (title, lines) = match &state.active_diff {
        Some(diff) => (
            format!(
                " Diff: {} (+{} / -{}) {} ",
                diff.file_path,
                diff.added,
                diff.removed,
                if fullscreen { "[Esc: back]" } else { "" }
            ),
            render_diff_lines(&diff.raw_diff, &state.theme),
        ),
        None => (
            " Diff Preview (none) ".to_string(),
            vec![Line::from(Span::styled(
                "No pending or recent file diffs.",
                state.theme.muted,
            ))],
        ),
    };
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_style)
                    .title(Span::styled(title, state.theme.diff_header)),
            )
            .scroll((state.diff_scroll, 0)),
        area,
    );
}

fn render_inspector_pane(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let border_style = if state.focus == FocusedPane::Inspector {
        state.theme.border_focused
    } else {
        state.theme.border
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(Span::styled(" Inspector [Tab] ", state.theme.title));

    let mut lines: Vec<Line<'static>> = Vec::new();

    if !state.sub_agents.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("▼ Sub-Agents ({})", state.sub_agents.len()),
            state.theme.heading,
        )));
        for sa in state.sub_agents.values() {
            let (glyph, style) = if sa.running {
                (state.spinner_glyph(), state.theme.warn)
            } else {
                ("✓", state.theme.ok)
            };
            lines.push(Line::from(vec![
                Span::raw("  ├─ "),
                Span::styled(format!("{glyph} "), style),
                Span::raw(format!(
                    "{} ({}, tools:{})",
                    sa.agent_id, sa.last_status, sa.tool_count
                )),
            ]));
        }
        lines.push(Line::from(String::new()));
    }

    lines.push(Line::from(Span::styled(
        format!("▼ Tool Calls ({})", state.tool_nodes.len()),
        state.theme.heading,
    )));
    if state.tool_nodes.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no tool calls yet)",
            state.theme.muted,
        )));
    } else {
        for (idx, node) in state.tool_nodes.iter().enumerate() {
            let (glyph, style) = match node.status {
                ToolNodeStatus::Running => (state.spinner_glyph(), state.theme.warn),
                ToolNodeStatus::Succeeded => ("✓", state.theme.ok),
                ToolNodeStatus::Failed => ("✗", state.theme.danger),
                ToolNodeStatus::AwaitingApproval => ("⏸", state.theme.warn),
            };
            let dur = node
                .duration_ms
                .map(|ms| format!(" ({ms}ms)"))
                .unwrap_or_default();
            let caret = if node.expanded { "▾" } else { "▸" };
            let focused_row =
                state.focus == FocusedPane::Inspector && idx == state.inspector_selected;
            let row_style = if focused_row {
                state.theme.highlight
            } else {
                style
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "{}{caret} {glyph} {} [{}]{dur}",
                    if focused_row { "> " } else { "  " },
                    node.tool_name,
                    node.agent_id
                ),
                row_style,
            )));
            if node.expanded {
                let preview = if node.args_preview.len() > 72 {
                    let mut cut = 72;
                    while cut > 0 && !node.args_preview.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    format!("{}...", &node.args_preview[..cut])
                } else {
                    node.args_preview.clone()
                };
                lines.push(Line::from(Span::styled(
                    format!("      args: {preview}"),
                    state.theme.muted,
                )));
            }
        }
    }

    if !state.todos.is_empty() {
        lines.push(Line::from(String::new()));
        lines.push(Line::from(Span::styled(
            format!("─ TODOs ({})", state.todos.len()),
            state.theme.heading,
        )));
        for t in &state.todos {
            lines.push(Line::from(Span::styled(
                format!("  [{}] {}", if t.done { "x" } else { " " }, t.text),
                if t.done {
                    state.theme.ok
                } else {
                    ratatui::style::Style::default()
                },
            )));
        }
    }

    if !state.loaded_skills.is_empty() {
        lines.push(Line::from(String::new()));
        lines.push(Line::from(Span::styled(
            format!("─ Skills ({})", state.loaded_skills.len()),
            state.theme.heading,
        )));
        for s in &state.loaded_skills {
            lines.push(Line::from(Span::styled(
                format!("  • {}:{} ({})", s.namespace, s.name, s.blake3_short),
                state.theme.muted,
            )));
        }
    }

    lines.push(Line::from(String::new()));
    lines.push(Line::from(Span::styled(
        "─ 🛡️ Guardian & Checkpoints",
        state.theme.heading,
    )));
    let cp_count = state
        .sessions
        .active()
        .map(|s| s.checkpoints.len())
        .unwrap_or(0);
    lines.push(Line::from(Span::styled(
        format!(
            "  Guardian: {} | Rewind pts: {cp_count}",
            if state.loaded_settings.settings.guardian.enabled {
                "ON"
            } else {
                "OFF"
            }
        ),
        state.theme.ok,
    )));

    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_slash_palette(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let items: Vec<ListItem> = state
        .slash_palette
        .matches
        .iter()
        .take(7)
        .enumerate()
        .map(|(idx, def)| {
            let marker = if idx == state.slash_palette.selected {
                "> "
            } else {
                "  "
            };
            let style = if idx == state.slash_palette.selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(
                format!(
                    "{marker}{:<16} [{}] {}",
                    def.name, def.category, def.description
                ),
                style,
            )))
        })
        .collect();

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(state.theme.border_focused)
                .title(Span::styled(
                    format!(
                        " / Commands ({} matches — ↑↓ select, Tab/Enter run) ",
                        state.slash_palette.matches.len()
                    ),
                    state.theme.title,
                )),
        ),
        area,
    );
}

fn render_file_picker(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let items: Vec<ListItem> = state
        .file_picker
        .matches
        .iter()
        .take(7)
        .enumerate()
        .map(|(idx, path)| {
            let marker = if idx == state.file_picker.selected {
                "> @"
            } else {
                "  @"
            };
            let style = if idx == state.file_picker.selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(format!("{marker}{path}"), style)))
        })
        .collect();

    frame.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(state.theme.border_focused)
                .title(Span::styled(
                    " @ Workspace Files (supports @file#L10-L45) ",
                    state.theme.title,
                )),
        ),
        area,
    );
}

fn render_input_box(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let border_style = if state.focus == FocusedPane::Input {
        state.theme.border_focused
    } else {
        state.theme.border
    };
    let chips = if state.composer.attached_files.is_empty() {
        String::new()
    } else {
        let joined: Vec<String> = state
            .composer
            .attached_files
            .iter()
            .map(|f| format!("{} (~{}t)", f.display_label(), f.estimated_tokens))
            .collect();
        format!(" [{}]", joined.join(", "))
    };
    let keymap_badge = if state.composer.keymap == EditorKeymap::Vim {
        format!(" [{}]", state.composer.vim_mode.badge())
    } else {
        String::new()
    };
    let title = format!(" Prompt{keymap_badge} [/:cmd | @file#L | !sh | Esc×2:rewind]{chips} ");
    frame.render_widget(
        Paragraph::new(format!("> {}", state.composer.text()))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_style)
                    .title(Span::styled(title, state.theme.title)),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn render_status_bar(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let m = &state.loaded_settings.settings.modes;
    let wf_style = match m.workflow_mode {
        WorkflowMode::Build => state.theme.warn,
        WorkflowMode::Plan | WorkflowMode::Review | WorkflowMode::Ask => state.theme.ok,
    };
    let gauge_style = match state.context_breakdown.level() {
        GaugeLevel::Normal => state.theme.ok,
        GaugeLevel::Warn => state.theme.warn,
        GaugeLevel::Critical => state.theme.danger,
    };

    let line = Line::from(vec![
        Span::styled(format!(" [{}] ", m.workflow_mode.label()), wf_style),
        Span::styled(
            format!(
                "{}·{} │ {} ({}) │ ",
                m.approval_policy.label(),
                m.sandbox_mode.label(),
                state.status.model_label,
                state
                    .loaded_settings
                    .settings
                    .model
                    .reasoning_effort
                    .label()
            ),
            state.theme.status_bar,
        ),
        Span::styled(
            format!(
                "Ctx {} {}% ",
                state.context_breakdown.render_bar(6),
                state.context_breakdown.percent()
            ),
            gauge_style,
        ),
        Span::styled(
            format!(
                "│ 🛡️{} │ {} │ ${:.4}",
                if state.loaded_settings.settings.guardian.enabled {
                    "ON"
                } else {
                    "OFF"
                },
                state.loaded_settings.settings.ui.editor_keymap.label(),
                state.status.estimated_cost_usd
            ),
            state.theme.status_bar,
        ),
    ]);
    frame.render_widget(Paragraph::new(line).style(state.theme.status_bar), area);
}

fn render_approval_modal(
    frame: &mut Frame,
    state: &HarnessAppState,
    modal: &ApprovalModalState,
    area: Rect,
) {
    let popup = area.centered(Constraint::Percentage(82), Constraint::Percentage(70));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.modal_border)
        .title(Span::styled(
            " ⚠ HUMAN APPROVAL REQUIRED [Esc/N: Deny] ",
            state.theme.modal_border,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let sections = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(4),
        Constraint::Length(3),
    ]);
    let [header_area, diff_area, footer_area] = inner.layout(&sections);

    let mut header_lines = vec![
        Line::from(vec![
            Span::styled("Tool: ", state.theme.bold),
            Span::styled(modal.tool_name.clone(), state.theme.inline_code),
            Span::raw("  │  "),
            Span::styled("Capability: ", state.theme.bold),
            Span::styled(format!("{:?}", modal.capability), state.theme.warn),
        ]),
        Line::from(format!("Summary: {}", modal.summary)),
    ];
    if let Some(warn) = &modal.taint_warning {
        header_lines.push(Line::from(Span::styled(
            format!("⚠ {warn}"),
            state.theme.danger,
        )));
    }
    frame.render_widget(Paragraph::new(header_lines), header_area);

    let diff_lines = match &modal.diff_preview {
        Some(raw) => render_diff_lines(raw, &state.theme),
        None => vec![Line::from(Span::styled(
            "(No unified diff preview provided for this action)",
            state.theme.muted,
        ))],
    };
    frame.render_widget(
        Paragraph::new(diff_lines)
            .block(
                Block::default()
                    .borders(Borders::TOP | Borders::BOTTOM)
                    .border_style(state.theme.border)
                    .title(Span::styled(
                        " Diff Preview [↑/↓ scroll] ",
                        state.theme.muted,
                    )),
            )
            .scroll((modal.diff_scroll, 0)),
        diff_area,
    );

    if let Some(fb) = &modal.feedback_input {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    "Deny Feedback (Enter to send, Esc back) > ",
                    state.theme.warn,
                ),
                Span::raw(fb.clone()),
            ])),
            footer_area,
        );
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(" [Y] Allow Once ", state.theme.ok),
                Span::raw("  "),
                Span::styled(" [A] Allow Session ", state.theme.title),
                Span::raw("  "),
                Span::styled(" [N] Deny ", state.theme.danger),
                Span::raw("  "),
                Span::styled(" [E] Deny + Feedback ", state.theme.warn),
            ])),
            footer_area,
        );
    }
}

fn render_model_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(78), Constraint::Percentage(58));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.border_focused)
        .title(Span::styled(" Model Registry (/model) ", state.theme.title));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let sections = Layout::vertical([Constraint::Min(4), Constraint::Length(3)]);
    let [list_area, footer_area] = inner.layout(&sections);

    let items: Vec<ListItem> = state
        .model_catalog
        .entries()
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let radio = if idx == state.model_catalog.active_index() {
                "●"
            } else {
                "○"
            };
            let style = if idx == state.model_modal.selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(
                format!(
                    " {radio} [{}] {:<14} │ {:<18} │ {}",
                    idx + 1,
                    entry.provider,
                    entry.model_id,
                    entry.display_endpoint()
                ),
                style,
            )))
        })
        .collect();
    frame.render_widget(List::new(items), list_area);

    let footer_lines = if let Some(input) = &state.model_modal.register_input {
        let mut ls = vec![Line::from(vec![
            Span::styled(
                "Register (<provider> <model_id> [base_url] [api_key_env]) > ",
                state.theme.warn,
            ),
            Span::raw(input.clone()),
        ])];
        if let Some(err) = &state.model_modal.error_message {
            ls.push(Line::from(Span::styled(
                format!("⚠ {err}"),
                state.theme.danger,
            )));
        }
        ls
    } else {
        vec![
            Line::from(Span::styled(
                "[Enter] Select  │  [+] Register new model  │  [Esc] Close",
                state.theme.title,
            )),
            Line::from(Span::styled(
                "CLI shortcut: /model add openai-compat qwen2.5-coder http://localhost:11434/v1",
                state.theme.muted,
            )),
        ]
    };
    frame.render_widget(Paragraph::new(footer_lines), footer_area);
}

fn render_config_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(76), Constraint::Percentage(68));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.border_focused)
        .title(Span::styled(
            " Settings (/config — Space/Enter: toggle, S: save local, Esc: close) ",
            state.theme.title,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let s = &state.loaded_settings.settings;
    let rows = [
        ("Workflow Mode", s.modes.workflow_mode.label().to_string()),
        (
            "Approval Policy",
            s.modes.approval_policy.label().to_string(),
        ),
        ("Sandbox Mode", s.modes.sandbox_mode.label().to_string()),
        ("Sandbox Network Access", s.modes.network_access.to_string()),
        (
            "Reasoning Effort",
            s.model.reasoning_effort.label().to_string(),
        ),
        ("Output Style", s.model.output_style.label().to_string()),
        ("Theme", s.ui.theme.label().to_string()),
        ("Editor Keymap", s.ui.editor_keymap.label().to_string()),
        ("Guardian Defense", s.guardian.enabled.to_string()),
    ];

    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(idx, (k, v))| {
            let selected = idx == (state.modal_selected % rows.len());
            let style = if selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(
                format!("{} {:<24} : {}", if selected { ">" } else { " " }, k, v),
                style,
            )))
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn render_permissions_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(76), Constraint::Percentage(56));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.modal_border)
        .title(Span::styled(
            " Permissions & Sandbox (/permissions — Space: cycle, R: reset cache, Esc: close) ",
            state.theme.modal_border,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let m = &state.loaded_settings.settings.modes;
    let eff = state.effective_policy();
    let rows = [
        ("Workflow Mode", m.workflow_mode.label().to_string()),
        ("Approval Policy", m.approval_policy.label().to_string()),
        ("Sandbox Mode", m.sandbox_mode.label().to_string()),
        ("Network Access", m.network_access.to_string()),
    ];
    let mut lines: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .map(|(idx, (k, v))| {
            let selected = idx == (state.modal_selected % rows.len());
            let style = if selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            Line::from(Span::styled(
                format!("{} {:<20} : {}", if selected { ">" } else { " " }, k, v),
                style,
            ))
        })
        .collect();
    lines.push(Line::from(String::new()));
    lines.push(Line::from(Span::styled(
        format!(
            "Effective Allowed Capabilities: {:?}",
            eff.allowed_capabilities
        ),
        state.theme.ok,
    )));
    lines.push(Line::from(Span::styled(
        format!(
            "Read-Only Enforced: {} | Auto-Deny Ask: {}",
            eff.is_read_only, eff.auto_deny_prompts
        ),
        state.theme.warn,
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_sessions_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(74), Constraint::Percentage(55));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.border_focused)
        .title(Span::styled(
            " Sessions (/sessions — Enter: switch, Esc: close) ",
            state.theme.title,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let list = state.sessions.list();
    let items: Vec<ListItem> = list
        .iter()
        .enumerate()
        .map(|(idx, rec)| {
            let active = rec.session_id == state.sessions.active_id();
            let selected = !list.is_empty() && idx == (state.modal_selected % list.len());
            let style = if selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(
                format!(
                    " {} {} │ {} │ checkpoints: {}",
                    if active { "●" } else { "○" },
                    rec.session_id,
                    rec.title,
                    rec.checkpoints.len()
                ),
                style,
            )))
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn render_rewind_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(76), Constraint::Percentage(55));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.modal_border)
        .title(Span::styled(
            " Rewind Checkpoint (Esc Esc / /rewind — Enter: rollback, Esc: cancel) ",
            state.theme.modal_border,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let cps = state
        .sessions
        .active()
        .map(|s| s.checkpoints.clone())
        .unwrap_or_default();
    if cps.is_empty() {
        frame.render_widget(
            Paragraph::new("No checkpoints recorded yet in this session."),
            inner,
        );
        return;
    }

    let items: Vec<ListItem> = cps
        .iter()
        .enumerate()
        .map(|(idx, cp)| {
            let selected = idx == (state.modal_selected % cps.len());
            let style = if selected {
                state.theme.highlight
            } else {
                ratatui::style::Style::default()
            };
            ListItem::new(Line::from(Span::styled(
                format!(
                    "{} {} (turn #{}) │ {} │ files: {}",
                    if selected { ">" } else { " " },
                    cp.id,
                    cp.turn_index,
                    cp.summary,
                    cp.file_snapshots.len()
                ),
                style,
            )))
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn render_setup_wizard_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(84), Constraint::Percentage(76));
    frame.render_widget(Clear, popup);

    let wiz = &state.setup_wizard;
    let title = match wiz.step {
        SetupStep::ChoosePreset => {
            " Rago Provider Setup [1/2] — Choose LLM Provider (↑/↓: select, Enter: next, S: mock, Esc: close) "
        }
        SetupStep::Configure => {
            " Rago Provider Setup [2/2] — Configure & Connect (↑/↓/Tab: field, Ctrl+T: test, Enter: save, Esc: back) "
        }
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.modal_border)
        .title(Span::styled(title, state.theme.modal_border));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    match wiz.step {
        SetupStep::ChoosePreset => {
            let mut lines = vec![
                Line::from(Span::styled(
                    "Chọn nhà cung cấp LLM để kết nối trực tiếp vào Rago Coding-Agent CLI:",
                    state.theme.title,
                )),
                Line::from(""),
            ];
            for (idx, preset) in wiz.presets.iter().enumerate() {
                let selected = idx == wiz.selected_preset;
                let style = if selected {
                    state.theme.highlight
                } else {
                    ratatui::style::Style::default()
                };
                let auth_tag = if preset.requires_api_key {
                    preset.default_api_key_env.unwrap_or("API key")
                } else {
                    "No API key needed"
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        " {} {}  [{}]  ({})",
                        if selected { "▶" } else { " " },
                        preset.display_name,
                        preset.default_model,
                        auth_tag
                    ),
                    style,
                )));
                if selected {
                    lines.push(Line::from(Span::styled(
                        format!("     └─ {}", preset.description),
                        state.theme.muted,
                    )));
                }
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Security: Raw API keys are NEVER written to config.toml (only env var names or ~/.rago/.env chmod 600).",
                state.theme.muted,
            )));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        }
        SetupStep::Configure => {
            let masked_key = if wiz.session_api_key.is_empty() {
                if wiz.env_key_detected() {
                    "(detected from environment)".to_string()
                } else if wiz.api_key_env.trim().is_empty() {
                    "(not required for local provider)".to_string()
                } else {
                    "(optional: type/paste key here or export env var)".to_string()
                }
            } else {
                "•".repeat(wiz.session_api_key.chars().count().min(28))
            };

            let rows: [(SetupField, &str, String); 7] = [
                (
                    SetupField::ModelId,
                    "Model ID         ",
                    wiz.model_id.clone(),
                ),
                (
                    SetupField::BaseUrl,
                    "Base URL         ",
                    if wiz.base_url.is_empty() {
                        "(default provider URL)".to_string()
                    } else {
                        wiz.base_url.clone()
                    },
                ),
                (
                    SetupField::ApiKeyEnv,
                    "API Key Env Var  ",
                    if wiz.api_key_env.is_empty() {
                        "(none)".to_string()
                    } else {
                        wiz.api_key_env.clone()
                    },
                ),
                (SetupField::SessionApiKey, "API Key (masked) ", masked_key),
                (
                    SetupField::SaveKeyToDotEnv,
                    "Save key to .env ",
                    if wiz.save_key_to_dotenv {
                        "[x] Save privately to ~/.rago/.env (chmod 600)".to_string()
                    } else {
                        "[ ] Session memory only (do not write to disk)".to_string()
                    },
                ),
                (
                    SetupField::Scope,
                    "Config Save Scope",
                    wiz.scope.label().to_string(),
                ),
                (
                    SetupField::Approval,
                    "Approval Policy  ",
                    format!("{} (Space/←/→ to cycle)", wiz.approval_policy.label()),
                ),
            ];

            let mut lines = vec![
                Line::from(Span::styled(
                    format!(
                        "Provider: {} ({})",
                        wiz.provider,
                        wiz.current_preset()
                            .map(|p| p.display_name)
                            .unwrap_or("Custom")
                    ),
                    state.theme.title,
                )),
                Line::from(""),
            ];

            for (field, label, val) in rows {
                let selected = wiz.current_field() == field;
                let style = if selected {
                    state.theme.highlight
                } else {
                    ratatui::style::Style::default()
                };
                lines.push(Line::from(Span::styled(
                    format!(" {} {} : {}", if selected { "▶" } else { " " }, label, val),
                    style,
                )));
            }

            lines.push(Line::from(""));
            if let Some(msg) = &wiz.status_message {
                lines.push(Line::from(Span::styled(msg.clone(), state.theme.warn)));
            } else {
                lines.push(Line::from(Span::styled(
                    "Press [Ctrl+T] to test reachability/credentials · [Enter] to Save & Connect Live · [Esc] Back",
                    state.theme.muted,
                )));
            }
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        }
    }
}

fn render_workspace_trust_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(76), Constraint::Percentage(46));
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.warn)
        .title(Span::styled(
            " Workspace Trust Gate — Security Check ",
            state.theme.warn,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let lines = vec![
        Line::from(Span::styled(
            format!("Workspace: {}", state.workspace_root.display()),
            state.theme.title,
        )),
        Line::from(""),
        Line::from(
            "Do you trust the files, `.rago/config.toml`, and build commands in this repository?",
        ),
        Line::from(Span::styled(
            "Rago always enforces Workspace Root Jail, PolicyGate HITL, and OS Sandbox isolation.",
            state.theme.muted,
        )),
        Line::from(""),
        Line::from(Span::styled(
            "  [Y / Enter]  Yes, trust this workspace (enable workspace-write & remember)",
            state.theme.ok,
        )),
        Line::from(Span::styled(
            "  [R / Esc]    Open in Read-Only Safe Mode (inspect code only, no writes/shell)",
            state.theme.warn,
        )),
        Line::from(Span::styled(
            "  [N / Q]      Quit safely",
            state.theme.danger,
        )),
    ];
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_project_init_modal(frame: &mut Frame, state: &HarnessAppState, area: Rect) {
    let popup = area.centered(Constraint::Percentage(78), Constraint::Percentage(56));
    frame.render_widget(Clear, popup);

    let wiz = &state.init_wizard;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(state.theme.modal_border)
        .title(Span::styled(
            " Rago Project Init (`rago init` — Space: toggle, Enter: create, Esc: cancel) ",
            state.theme.modal_border,
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let items = [
        (
            wiz.create_agents_md,
            "AGENTS.md",
            format!(
                "Project guidelines & {} verification commands",
                wiz.stack.label()
            ),
        ),
        (
            wiz.create_project_config,
            ".rago/config.toml",
            "Shared project mode & sandbox defaults (safe to commit)".to_string(),
        ),
        (
            wiz.create_sample_command,
            ".rago/commands/quick-review.toml",
            "Starter custom slash command (`/quick-review`)".to_string(),
        ),
        (
            wiz.update_gitignore,
            ".gitignore",
            "Ensure `.rago/config.local.toml`, `.rago/rago.db`, `.rago/.env` are ignored"
                .to_string(),
        ),
    ];

    let mut lines = vec![
        Line::from(Span::styled(
            format!(
                "Workspace: {}  │  Detected Stack: {}",
                state.workspace_root.display(),
                wiz.stack.label()
            ),
            state.theme.title,
        )),
        Line::from(""),
    ];

    for (idx, (checked, name, desc)) in items.iter().enumerate() {
        let selected = idx == wiz.selected_idx;
        let style = if selected {
            state.theme.highlight
        } else {
            ratatui::style::Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!(
                " {} [{}] {:<34} {}",
                if selected { "▶" } else { " " },
                if *checked { "x" } else { " " },
                name,
                desc
            ),
            style,
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Existing files are never overwritten (100% idempotent).",
        state.theme.muted,
    )));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

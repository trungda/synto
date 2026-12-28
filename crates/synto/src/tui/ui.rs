use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use synto_core::worktree::Changes;
use synto_store::{Status, now_millis};

use super::input::Input;
use super::{App, Confirm, Mode, NewForm};
use crate::view::{age, context_sign, glyph, tilde, tokens, usage};

pub fn draw(frame: &mut Frame<'_>, app: &mut App<'_>) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(frame.area());
    draw_header(frame, header, app);
    let [list, detail] =
        Layout::horizontal([Constraint::Percentage(38), Constraint::Percentage(62)]).areas(body);
    draw_list(frame, list, app);
    draw_detail(frame, detail, app);
    draw_footer(frame, footer, app);

    match &app.mode {
        Mode::New(form) => draw_new_form(frame, form),
        Mode::Diff {
            title,
            text,
            scroll,
        } => {
            let area = centered(frame.area(), 90, 90);
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new(diff_text(text))
                    .block(
                        Block::bordered().title(format!(" {title} ")).title_bottom(
                            " j/k scroll · space/PgDn page · g/G top/bottom · q close ",
                        ),
                    )
                    .scroll((*scroll, 0)),
                area,
            );
        }
        Mode::Help => draw_help(frame, &app.back_keys),
        _ => {}
    }
}

fn status_style(status: Status) -> Style {
    match status {
        Status::Starting => Style::new().fg(Color::Gray),
        Status::Running => Style::new().fg(Color::Green),
        Status::Waiting => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        Status::Idle => Style::new().fg(Color::Cyan),
        Status::Exited => Style::new().fg(Color::DarkGray),
        Status::Killed => Style::new().fg(Color::Red),
    }
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, app: &App<'_>) {
    let count = |status| app.workers.iter().filter(|t| t.status == status).count();
    let session = match &app.session {
        Some(name) => format!("session {name}"),
        None => "new session".to_owned(),
    };
    let mut spans = vec![
        " synto ".bold().reversed(),
        Span::styled(format!(" {session}  "), Style::new().dark_gray()),
    ];
    for status in [
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Starting,
        Status::Exited,
        Status::Killed,
    ] {
        let n = count(status);
        if n > 0 {
            spans.push(Span::styled(
                format!("{} {n} {status}  ", glyph(status)),
                status_style(status),
            ));
        }
    }
    if !app.stats.is_empty() {
        spans.push(Span::styled(
            format!("Σ {}  ", usage(&app.total_usage())),
            Style::new().cyan(),
        ));
    }
    if app.hide_finished {
        spans.push("(finished hidden — a to show)".dark_gray());
    }
    frame.render_widget(Line::from(spans), area);
}

fn draw_list(frame: &mut Frame<'_>, area: Rect, app: &App<'_>) {
    let items: Vec<ListItem<'_>> = app
        .rows
        .iter()
        .map(|(depth, index)| {
            let worker = &app.workers[*index];
            let mut spans = vec![
                Span::raw("  ".repeat(*depth)),
                Span::styled(
                    format!("{} ", glyph(worker.status)),
                    status_style(worker.status),
                ),
                Span::raw(worker.name().to_owned()),
                Span::styled(
                    format!("  {} · {}", worker.agent, age(worker.updated_at)),
                    Style::new().dark_gray(),
                ),
            ];
            if let Some(prs) = app.prs.get(&worker.id) {
                let label = if prs.len() == 1 { "PR" } else { "PRs" };
                spans.push(Span::styled(
                    format!(" · {} {label}", prs.len()),
                    Style::new().fg(Color::Magenta),
                ));
            }
            if let Some(changes) = app.git.get(&worker.id)
                && changes.uncommitted > 0
            {
                spans.push(Span::styled(
                    format!(" · ±{}", changes.uncommitted),
                    Style::new().fg(Color::Yellow),
                ));
            }
            if worker.status == Status::Waiting {
                spans.push(Span::styled("  needs you", status_style(Status::Waiting)));
            }
            let stats = app.stats.get(&worker.id);
            if let Some(sign) = context_sign(
                stats.map_or(0, |stats| stats.context),
                stats.map_or(0, |stats| stats.compactions),
                app.synto.config.refresh.warn_tokens,
                worker.refreshing_since.is_some(),
            ) {
                spans.push(Span::styled(
                    format!("  {sign}"),
                    Style::new().fg(Color::Yellow),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let empty = items.is_empty();
    let list = List::new(items)
        .block(Block::bordered().title(" workers "))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("▶ ");
    let mut state = ListState::default().with_selected((!empty).then_some(app.selected));
    frame.render_stateful_widget(list, area, &mut state);
    if empty {
        let inner = area.inner(ratatui::layout::Margin::new(2, 1));
        let mut text = format!(
            "No workers yet.\n\n\
             Press n, type what an agent should do, press enter.\n\
             It gets its own git worktree and its own terminal.\n\n\
             enter jumps into a worker; {} comes back.\n\
             Agents keep running when you quit or close the terminal;\n\
             `synto attach` reopens the session.\n\n\
             ? lists every key.",
            app.back_keys
        );
        if !app.others.is_empty() {
            text.push_str("\n\nEarlier sessions (quit, then `synto attach NAME`):");
            for session in &app.others {
                text.push_str(&format!(
                    "\n  {} · {} worker{}, {} live",
                    session.name,
                    session.workers,
                    if session.workers == 1 { "" } else { "s" },
                    session.live
                ));
            }
        }
        frame.render_widget(
            Paragraph::new(text).wrap(Wrap { trim: false }).dark_gray(),
            inner,
        );
    }
}

fn draw_detail(frame: &mut Frame<'_>, area: Rect, app: &App<'_>) {
    let Some(worker) = app.selected_worker() else {
        frame.render_widget(Block::bordered().title(" detail "), area);
        return;
    };
    let detail = &app.detail;
    let mut lines: Vec<Line<'_>> = Vec::new();
    let field = |lines: &mut Vec<Line<'_>>, name: &str, value: String| {
        lines.push(Line::from(vec![
            Span::styled(format!("{name:>8}  "), Style::new().dark_gray()),
            Span::raw(value),
        ]));
    };
    let status = match worker.exit_code {
        Some(code) if worker.status == Status::Exited => format!("exited ({code})"),
        _ => worker.status.to_string(),
    };
    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", glyph(worker.status)),
            status_style(worker.status),
        ),
        Span::styled(worker.name().to_owned(), Style::new().bold()),
        Span::styled(format!("  {status}"), status_style(worker.status)),
        Span::styled(
            format!(" · {} ago", age(worker.updated_at)),
            Style::new().dark_gray(),
        ),
    ]));
    if worker.status == Status::Starting && now_millis() - worker.updated_at > 10_000 {
        lines.push(Line::styled(
            "agent hasn't reported in — check its screen below (a trust or login prompt?)",
            status_style(Status::Waiting),
        ));
    }
    field(
        &mut lines,
        "worker",
        format!("{} (#{}) · e to rename", worker.handle, worker.id),
    );
    field(&mut lines, "agent", worker.agent.clone());
    if let Some(project) = &worker.project {
        field(&mut lines, "project", project.clone());
    }
    field(&mut lines, "dir", worker.dir.clone());
    if let Some(branch) = &worker.branch {
        field(&mut lines, "branch", branch.clone());
    }
    if let Some(changes) = app.git.get(&worker.id) {
        field(&mut lines, "changes", describe_changes(changes));
    }
    if let Some(parent) = worker
        .parent_id
        .and_then(|id| app.workers.iter().find(|t| t.id == id))
    {
        field(&mut lines, "parent", parent.name().to_owned());
    }
    if let Some(stats) = app.stats.get(&worker.id) {
        field(&mut lines, "tokens", usage(&stats.usage));
        let refresh = &app.synto.config.refresh;
        let mut context = format!(
            "{} (flagged at {}",
            tokens(stats.context),
            tokens(refresh.warn_tokens)
        );
        if refresh.auto {
            context.push_str(&format!(
                ", auto-refresh at {}",
                tokens(refresh.auto_tokens)
            ));
        }
        context.push(')');
        if stats.compactions > 0 {
            context.push_str(&format!(" · compacted {}×", stats.compactions));
        }
        if worker.refreshing_since.is_some() {
            context.push_str(" · refreshing");
        }
        field(&mut lines, "context", context);
    }
    // Only worth a section when the agent left its own directory.
    if detail.repos.iter().any(|repo| !repo.own) {
        for (i, repo) in detail.repos.iter().enumerate() {
            let mut value = tilde(&repo.root);
            if let Some(branch) = &repo.branch {
                value.push_str(&format!(" · {branch}"));
            }
            if repo.own {
                value.push_str(" (worker worktree)");
            }
            if i == 0 {
                value.push_str("   ← latest, o opens");
            }
            field(&mut lines, if i == 0 { "repos" } else { "" }, value);
        }
    }
    if let Some(tool) = &detail.activity.last_tool {
        field(&mut lines, "doing", tool.clone());
    } else if let Some(changed) = detail.screen_changed {
        let since = now_millis() - changed.elapsed().as_millis() as i64;
        field(
            &mut lines,
            "screen",
            format!("last changed {} ago", age(since)),
        );
    }

    if let Some(prs) = app.prs.get(&worker.id) {
        lines.push(Line::default());
        lines.push(Line::styled("pull requests", Style::new().bold()));
        for pr in prs {
            let mut spans = vec![Span::raw(format!("  #{} ", pr.number))];
            if let Some(title) = &pr.title {
                spans.push(Span::raw(format!("{title}  ")));
            }
            if let Some(state) = &pr.state {
                let color = match state.as_str() {
                    "OPEN" => Color::Green,
                    "MERGED" => Color::Magenta,
                    _ => Color::Red,
                };
                spans.push(Span::styled(state.to_lowercase(), Style::new().fg(color)));
            }
            if let Some(checks) = &pr.checks {
                let color = match checks.as_str() {
                    "passing" => Color::Green,
                    "failing" => Color::Red,
                    _ => Color::Yellow,
                };
                spans.push(Span::raw(" · checks "));
                spans.push(Span::styled(checks.clone(), Style::new().fg(color)));
            }
            lines.push(Line::from(spans));
            // On its own line and in full, so the terminal can make it a link.
            lines.push(Line::raw(format!("    {}", pr.url)));
        }
    }

    if !detail.subagents.is_empty() {
        let running = detail.subagents.iter().filter(|s| !s.finished).count();
        lines.push(Line::default());
        lines.push(Line::styled(
            format!(
                "sub-agents ({running} running, {} done)",
                detail.subagents.len() - running
            ),
            Style::new().bold(),
        ));
        for agent in &detail.subagents {
            let (mark, style) = if agent.finished {
                ("✓", Style::new().dark_gray())
            } else {
                ("⟳", Style::new().green())
            };
            lines.push(Line::from(vec![
                Span::styled(format!("  {mark} "), style),
                Span::raw(agent.description.clone()),
                Span::styled(
                    format!(
                        "  {} · {}",
                        age(agent.updated_ms),
                        agent.last_tool.as_deref().unwrap_or(&agent.agent_type)
                    ),
                    Style::new().dark_gray(),
                ),
            ]));
        }
    }
    if let Some(text) = &detail.activity.last_text {
        lines.push(Line::default());
        lines.push(Line::styled("last message", Style::new().bold()));
        for line in text.lines().take(6) {
            lines.push(Line::raw(line.to_owned()));
        }
    }

    // Rows once long lines (a deep `dir`, say) wrap inside the borders.
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let rows: usize = lines
        .iter()
        .map(|line| line.width().div_ceil(inner_width).max(1))
        .sum();
    let info_height = (rows as u16 + 2).min(area.height / 2).max(3);
    let [info, screen] =
        Layout::vertical([Constraint::Length(info_height), Constraint::Min(3)]).areas(area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" detail ")),
        info,
    );

    let block = if detail.scroll > 0 {
        Block::bordered()
            .title(format!(" screen · ↑{} lines · paused ", detail.scroll))
            .title_bottom(" PgDn / wheel down to follow live ")
            .border_style(Style::new().yellow())
    } else {
        Block::bordered().title(" screen ")
    };
    detail.screen_area.set(block.inner(screen));
    let body = match detail.shown() {
        Some(screen) => {
            let all: Vec<&str> = screen.lines().collect();
            detail
                .visible_lines(all.len())
                .map(|i| match &detail.selection {
                    Some(selection) => selection.highlight(i, all[i]),
                    None => Line::raw(all[i]),
                })
                .collect()
        }
        None if detail.loaded => Text::styled(
            "no pane — r to resume, D to remove",
            Style::new().dark_gray(),
        ),
        None => Text::default(),
    };
    frame.render_widget(Paragraph::new(body).block(block), screen);
}

/// An input's text with its cursor shown when `focused`: the character under
/// it reversed, or a block at the end.
fn input_spans(input: &Input, focused: bool) -> Vec<Span<'static>> {
    let (before, at, after) = input.display();
    if !focused {
        return vec![Span::raw(format!(
            "{before}{}{after}",
            at.unwrap_or_default()
        ))];
    }
    let cursor = match at {
        Some(at) => Span::styled(at, Style::new().add_modifier(Modifier::REVERSED)),
        None => "█".slow_blink(),
    };
    vec![Span::raw(before), cursor, Span::raw(after)]
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, app: &App<'_>) {
    let line = match &app.mode {
        Mode::Rename(input) => {
            let mut spans = vec![" rename ▸ ".bold().yellow()];
            spans.extend(input_spans(input, true));
            spans.push("   enter save (empty = handle) · esc cancel".dark_gray());
            Line::from(spans)
        }
        Mode::Send(input) => {
            let mut spans = vec![" message ▸ ".bold().yellow()];
            spans.extend(input_spans(input, true));
            spans.push("   enter send · esc cancel".dark_gray());
            Line::from(spans)
        }
        Mode::Confirm(Confirm::Stop(id)) => {
            Line::from(format!(" stop `{id}`? (kills its pane; dir and worktree kept)  y / n")).yellow()
        }
        Mode::Confirm(Confirm::Remove(id)) => Line::from(format!(
            " remove `{id}`? (pane, worktree, worker dir; branch kept)  y / F force / n"
        ))
        .red(),
        _ => match &app.message {
            Some((text, true)) => Line::from(format!(" {text}")).red(),
            Some((text, false)) => Line::from(format!(" {text}")).green(),
            None => Line::from(format!(
                " n new · enter jump ({} back) · ? help · q quit · s shell · m message · d diff · o editor · r refresh/resume · x stop · D remove · e rename",
                app.back_keys
            ))
            .dark_gray(),
        },
    };
    frame.render_widget(line, area);
}

fn draw_new_form(frame: &mut Frame<'_>, form: &NewForm) {
    let area = centered(frame.area(), 70, 40);
    frame.render_widget(Clear, area);
    let mut lines = Vec::new();
    for (i, (label, hint)) in NewForm::LABELS.iter().zip(NewForm::HINTS).enumerate() {
        let focused = i == form.focus;
        let marker = if focused { "▸" } else { " " };
        let mut spans = vec![Span::styled(
            format!("{marker} {label:>6}  "),
            if focused {
                Style::new().yellow().bold()
            } else {
                Style::new()
            },
        )];
        spans.extend(input_spans(&form.fields[i], focused));
        lines.push(Line::from(spans));
        lines.push(Line::styled(
            format!("          {hint}"),
            Style::new().dark_gray(),
        ));
    }
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .title(" new worker — type what the agent should do ")
                .title_bottom(" enter start · tab/↑↓ other fields · esc cancel "),
        ),
        area,
    );
}

/// `2 uncommitted files · 5 files +120 −14 since start, 3 commits · ↑1 ↓2`.
fn describe_changes(changes: &Changes) -> String {
    let mut parts = Vec::new();
    parts.push(match changes.uncommitted {
        0 => "clean".to_owned(),
        1 => "1 uncommitted file".to_owned(),
        n => format!("{n} uncommitted files"),
    });
    if let Some(since) = changes.since_base {
        let files = if since.files == 1 { "file" } else { "files" };
        let commits = if since.commits == 1 {
            "commit"
        } else {
            "commits"
        };
        parts.push(format!(
            "{} {files} +{} −{} since start, {} {commits}",
            since.files, since.added, since.removed, since.commits
        ));
    }
    match changes.upstream {
        Some((0, 0)) => parts.push("pushed".to_owned()),
        Some((ahead, behind)) => {
            let mut sync = Vec::new();
            if ahead > 0 {
                sync.push(format!("↑{ahead} unpushed"));
            }
            if behind > 0 {
                sync.push(format!("↓{behind} behind"));
            }
            parts.push(sync.join(" "));
        }
        None => {}
    }
    parts.join(" · ")
}

fn draw_help(frame: &mut Frame<'_>, back_keys: &str) {
    let area = centered(frame.area(), 70, 70);
    frame.render_widget(Clear, area);
    let text = format!(
        "\
enter   jump to the worker's window ({back_keys} comes back here)
n       start a new worker: type what the agent should do, press enter
s       shell in the repo the agent last worked in, in a window next to the
        agent's ({back_keys} comes back; s again returns to the same shell)
o       open the repo the agent last worked in with your editor
        ([editor] in config.toml; default $VISUAL / $EDITOR / code)
m       type a message into the agent (paste works, multi-line ok)
e       rename the worker (display name only)
r       refresh a live Claude worker: it updates its notes, then continues in a
        fresh conversation primed with them (⚠ marks heavy conversations);
        on a stopped worker, resume its conversation in a new pane
R       resume this session's workers lost in a crash or reboot
x       stop: kill the pane, keep dir / worktree / history
d       diff of the worker's worktree since it started
D       remove: pane, worktree, worker dir and history (branch kept)
a       show / hide finished workers
j k     move · g G top / bottom
PgUp    scroll the screen pane back (also PgDn, Ctrl-u/d, mouse wheel);
        it pauses while scrolled and follows live again at the bottom
drag    select text in the screen pane; releasing the button copies it
In text boxes: ←/→ move, Option-←/→ by word, Home/End or Ctrl-A/E, Ctrl-W/U/K delete.
q       quit (agents keep running)

Statuses: ● running  ◉ waiting for you  ○ idle  ◌ starting  ✓ exited  ✗ killed
±N: files with uncommitted changes in the worker's worktree
Claude workers report status through hooks (or, if those never run, their
transcript); other agents show running until they exit (the screen line shows when output last changed).

Inside a worker's window, the status line shows who needs you and the
key back here (status_line in config.toml). Every `synto` is its own
dashboard; several can show the same session.

Sessions: `synto` starts a new one, `synto attach [NAME]` reopens one, `synto ls` lists them.
CLI: synto new/ls/show/jump/send/stop/resume/refresh/rm/path/wait/diff — see synto --help"
    );
    frame.render_widget(
        Paragraph::new(text).block(
            Block::bordered()
                .title(" help ")
                .title_bottom(" any key to close "),
        ),
        area,
    );
}

fn diff_text(text: &str) -> Text<'_> {
    text.lines()
        .map(|line| {
            let style = if line.starts_with("+++") || line.starts_with("---") {
                Style::new().bold()
            } else if line.starts_with('+') {
                Style::new().green()
            } else if line.starts_with('-') {
                Style::new().red()
            } else if line.starts_with("@@") {
                Style::new().cyan()
            } else if line.starts_with("diff ") {
                Style::new().yellow().bold()
            } else {
                Style::new()
            };
            Line::styled(line, style)
        })
        .collect()
}

fn centered(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let [_, middle, _] = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .areas(area);
    let [_, center, _] = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .areas(middle);
    center
}

#[cfg(test)]
mod tests {
    use synto_core::worktree::SinceBase;

    use super::*;

    #[test]
    fn changes_read_like_git() {
        let clean = Changes::default();
        assert_eq!(describe_changes(&clean), "clean");
        let busy = Changes {
            uncommitted: 2,
            upstream: Some((1, 2)),
            since_base: Some(SinceBase {
                files: 5,
                added: 120,
                removed: 14,
                commits: 1,
            }),
        };
        assert_eq!(
            describe_changes(&busy),
            "2 uncommitted files · 5 files +120 −14 since start, 1 commit · ↑1 unpushed ↓2 behind"
        );
        let pushed = Changes {
            uncommitted: 1,
            upstream: Some((0, 0)),
            since_base: None,
        };
        assert_eq!(describe_changes(&pushed), "1 uncommitted file · pushed");
    }
}

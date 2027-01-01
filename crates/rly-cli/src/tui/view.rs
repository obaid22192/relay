//! Drawing: a pure function of the model. No input, no network.

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use rly_core::{
    GateRunError, GovernanceMode, PendingApproval, SelfHealPhase, StateNode, VerificationState,
};

use super::graph;
use super::model::{AgentRow, ComputeForm, Connection, Modal, Model, Panel, Selected};
use crate::format::{approval_kind, short_id, AUTO_HANDOFF_OFF};

/// Below this size there is no detail pane (Enter still opens the detail).
const FULL_LAYOUT: (u16, u16) = (80, 24);
/// Below this size only the focused panel is drawn.
const STACKED_LAYOUT: (u16, u16) = (60, 16);
/// Report bytes shown in the detail; more would make scrolling slow.
const DETAIL_REPORT_BYTES: usize = 64 * 1024;

pub const KEYS_HELP: &str = "\
Tab, Shift+Tab    next / previous panel
Up, Down, k, j    move the selection (PgUp, PgDn: 10 rows)
Enter             open or close the detail of the selected row
h                 hand off the selected agent
e                 switch the selected agent's CLI, model or effort
a                 attach to the selected agent
g                 run the Shadow Gate now
p                 promote (from the State DAG: one workspace or everything)
y, n              approve / reject the selected approval
r                 refresh
?                 this help
q, Ctrl+C         quit (rlyd and the agents keep running)
Changes are sent only after you confirm them with Enter; Esc cancels.";

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub ascii: bool,
    pub color: bool,
}

impl Theme {
    fn fg(self, color: Color) -> Style {
        if self.color {
            Style::new().fg(color)
        } else {
            Style::new()
        }
    }

    fn dim(self) -> Style {
        self.fg(Color::DarkGray)
    }

    fn pick<T>(self, unicode: T, ascii: T) -> T {
        if self.ascii {
            ascii
        } else {
            unicode
        }
    }

    /// Node symbol and colour of a verification status.
    fn verification(self, state: &VerificationState) -> (char, Style) {
        match state {
            VerificationState::Unverified => (self.pick('○', 'o'), self.dim()),
            VerificationState::Queued => (self.pick('◌', 'q'), self.fg(Color::Yellow)),
            VerificationState::Integrated(_) => (self.pick('●', '*'), self.fg(Color::Green)),
            VerificationState::Conflict(_) => (self.pick('≠', '!'), self.fg(Color::Magenta)),
            VerificationState::Failed(_) => (self.pick('✗', 'x'), self.fg(Color::Red)),
        }
    }

    fn fit(self, text: &str, width: usize) -> String {
        fit(text, width, self.pick("…", "~"))
    }
}

pub fn draw(model: &Model, theme: Theme, frame: &mut Frame) {
    let area = frame.area();
    let areas = Areas::new(model, theme, area);
    if let Some(rect) = areas.agents {
        draw_agents(model, theme, frame, rect);
    }
    if let Some(rect) = areas.dag {
        draw_dag(model, theme, frame, rect);
    }
    if let Some(rect) = areas.gate {
        draw_gate(model, theme, frame, rect);
    }
    if let Some(rect) = areas.detail {
        draw_detail_pane(model, theme, frame, rect);
    }
    if let Some(rect) = areas.approvals {
        draw_approvals(model, theme, frame, rect);
    }
    draw_message(model, theme, frame, areas.message);
    draw_status(model, theme, frame, areas.status);
    draw_hints(model, theme, frame, areas.hints);
    if let Some(modal) = &model.modal {
        draw_modal(model, modal, theme, frame, area);
    }
}

/// The buffer as plain text, one line per row.
pub fn buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut line = String::new();
        // A wide character owns the cell after it.
        let mut covered = 0;
        for x in area.left()..area.right() {
            if covered > 0 {
                covered -= 1;
                continue;
            }
            let symbol = buffer[(x, y)].symbol();
            covered = Span::raw(symbol).width().saturating_sub(1);
            line.push_str(symbol);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Keep an open detail's scroll position inside its text.
pub fn clamp_scroll(model: &mut Model, theme: Theme, area: Rect) {
    if let Some(Modal::Detail { scroll }) = model.modal {
        let inner = inner(area);
        let lines = detail_text(model, theme, usize::from(inner.width)).lines();
        let max = lines.saturating_sub(usize::from(inner.height));
        model.modal = Some(Modal::Detail {
            scroll: scroll.min(max),
        });
    }
}

// --- Layout --------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Areas {
    agents: Option<Rect>,
    dag: Option<Rect>,
    gate: Option<Rect>,
    detail: Option<Rect>,
    approvals: Option<Rect>,
    message: Rect,
    status: Rect,
    hints: Rect,
}

impl Areas {
    fn new(model: &Model, theme: Theme, area: Rect) -> Self {
        let message_rows = message_lines(model, theme, area.width)
            .len()
            .min(usize::from(area.height / 3).max(1)) as u16;
        let [body, message, status, hints] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(if area.height >= 2 { message_rows } else { 0 }),
            Constraint::Length(1),
            Constraint::Length(u16::from(area.height >= 8)),
        ])
        .areas(area);
        let mut areas = Self {
            message,
            status,
            hints,
            ..Self::default()
        };

        if area.width < STACKED_LAYOUT.0 || area.height < STACKED_LAYOUT.1 {
            let only = Some(body);
            match model.focus {
                Panel::Agents => areas.agents = only,
                Panel::Dag => areas.dag = only,
                Panel::Gate => areas.gate = only,
                Panel::Approvals => areas.approvals = only,
            }
            return areas;
        }

        let agents = rows_with_frame(model.agent_rows().len() + 1, 4, body.height / 3);
        let notices = model.approvals().len() + model.alerts.len().min(3);
        let approvals = rows_with_frame(notices, 3, (body.height / 5).max(4));
        let [agents, middle, approvals] = Layout::vertical([
            Constraint::Length(agents),
            Constraint::Fill(1),
            Constraint::Length(approvals),
        ])
        .areas(body);
        let [dag, right] =
            Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
                .areas(middle);
        areas.agents = Some(agents);
        areas.dag = Some(dag);
        areas.approvals = Some(approvals);
        if area.width >= FULL_LAYOUT.0 && area.height >= FULL_LAYOUT.1 {
            let [gate, detail] =
                Layout::vertical([Constraint::Percentage(45), Constraint::Percentage(55)])
                    .areas(right);
            areas.gate = Some(gate);
            areas.detail = Some(detail);
        } else {
            areas.gate = Some(right);
        }
        areas
    }
}

fn rows_with_frame(rows: usize, min: u16, max: u16) -> u16 {
    u16::try_from(rows + 2)
        .unwrap_or(u16::MAX)
        .clamp(min, max.max(min))
}

fn inner(area: Rect) -> Rect {
    if area.width < 4 || area.height < 3 {
        area
    } else {
        Rect::new(area.x + 1, area.y + 1, area.width - 2, area.height - 2)
    }
}

const ASCII_BORDER: border::Set = border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

const ASCII_FOCUSED_BORDER: border::Set = border::Set {
    horizontal_top: "=",
    horizontal_bottom: "=",
    ..ASCII_BORDER
};

fn draw_panel(
    theme: Theme,
    frame: &mut Frame,
    area: Rect,
    title: &str,
    focused: bool,
    lines: Vec<Line>,
) {
    let content = inner(area);
    if content != area {
        let (set, style) = if focused {
            (
                theme.pick(border::THICK, ASCII_FOCUSED_BORDER),
                theme.fg(Color::Cyan),
            )
        } else {
            (theme.pick(border::PLAIN, ASCII_BORDER), theme.dim())
        };
        let title = theme.fit(title, usize::from(content.width).saturating_sub(2));
        let title_style = if focused {
            theme.fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let block = Block::bordered()
            .border_set(set)
            .border_style(style)
            .title(Span::styled(format!(" {title} "), title_style));
        frame.render_widget(block, area);
    }
    frame.render_widget(Paragraph::new(lines), content);
}

/// The slice of `len` rows to show in `height` so that `selected` is in view.
fn window(len: usize, height: usize, selected: usize) -> std::ops::Range<usize> {
    let start = selected
        .saturating_sub(height / 2)
        .min(len.saturating_sub(height));
    start..len.min(start + height)
}

/// Mark a row: `>` for the selection, reversed as well in the focused panel.
fn row_line<'a>(mut spans: Vec<Span<'a>>, selected: bool, focused: bool) -> Line<'a> {
    spans.insert(0, Span::raw(if selected { "> " } else { "  " }));
    let line = Line::from(spans);
    if selected && focused {
        line.style(Style::new().add_modifier(Modifier::REVERSED))
    } else {
        line
    }
}

fn plain_lines(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap(text, width)
        .into_iter()
        .map(|line| Line::styled(line, style))
        .collect()
}

// --- Agents --------------------------------------------------------------------------------

struct Column {
    title: &'static str,
    max: usize,
    /// When space is short, the column with the lowest rank goes first.
    rank: u8,
}

const AGENT_COLUMNS: [Column; 9] = {
    const fn column(title: &'static str, max: usize, rank: u8) -> Column {
        Column { title, max, rank }
    }
    [
        column("AGENT", 20, 9),
        column("ROLE", 8, 4),
        column("CLI/MODEL [EFFORT]", 34, 6),
        column("STATUS", 11, 8),
        column("CONTEXT", 24, 7),
        column("TOKENS", 7, 3),
        column("COST", 8, 2),
        column("HANDOFFS", 8, 1),
        column("SELF-HEAL", 16, 5),
    ]
};
const ACTIVITY_MIN_WIDTH: usize = 12;

fn draw_agents(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let focused = model.focus == Panel::Agents;
    let agents = model.agent_rows();
    let title = format!("Agents ({})", agents.len());
    let content = inner(area);
    let width = usize::from(content.width);
    if agents.is_empty() {
        let text = "No agents are running. Start a team with `rly up --team <name>` or one agent \
                    with `rly run --cli claude \"<task>\"`.";
        let lines = plain_lines(text, width, theme.dim());
        draw_panel(theme, frame, area, &title, focused, lines);
        return;
    }

    let rows: Vec<Vec<(String, Style)>> = agents
        .iter()
        .map(|agent| agent_cells(model, theme, *agent))
        .collect();
    let available = width.saturating_sub(2);
    let mut columns: Vec<(usize, usize)> = AGENT_COLUMNS
        .iter()
        .enumerate()
        .map(|(at, column)| {
            let cells = rows.iter().map(|row| text_width(&row[at].0));
            let natural = cells.chain([column.title.len()]).max().unwrap_or(0);
            (at, natural.min(column.max.max(column.title.len())))
        })
        .collect();
    let used = |columns: &[(usize, usize)]| columns.iter().map(|(_, w)| w + 1).sum::<usize>();
    while columns.len() > 1 && used(&columns) > available + 1 {
        let least = (0..columns.len()).min_by_key(|i| AGENT_COLUMNS[columns[*i].0].rank);
        columns.remove(least.unwrap_or(0));
    }
    let activity_width = available.saturating_sub(used(&columns));
    let show_activity = activity_width >= ACTIVITY_MIN_WIDTH;

    let mut header = vec![Span::raw("  ")];
    for (at, w) in &columns {
        header.push(Span::raw(pad(AGENT_COLUMNS[*at].title, *w + 1)));
    }
    if show_activity {
        header.push(Span::raw("LAST ACTIVITY"));
    }
    let mut lines = vec![Line::from(header).style(theme.dim())];

    let selected = model.agent_index();
    let visible = usize::from(content.height).saturating_sub(1);
    for at in window(rows.len(), visible, selected) {
        let mut spans = Vec::with_capacity(columns.len() + 1);
        for (column, w) in &columns {
            let (text, style) = &rows[at][*column];
            spans.push(Span::styled(pad(&theme.fit(text, *w), *w + 1), *style));
        }
        if show_activity {
            if let Some(activity) = model.activity.get(agents[at].id()) {
                let text = one_line(&activity.text);
                spans.push(Span::raw(theme.fit(&text, activity_width)));
            }
        }
        lines.push(row_line(spans, at == selected, focused));
    }
    draw_panel(theme, frame, area, &title, focused, lines);
}

/// Cells in the order of `AGENT_COLUMNS`.
fn agent_cells(model: &Model, theme: Theme, agent: AgentRow) -> Vec<(String, Style)> {
    let telemetry = model.telemetry(agent.id());
    let plain = Style::new();
    let (gauge, gauge_style) = match telemetry {
        Some(t) => {
            let (mut text, style) = gauge(model, theme, agent.id(), t.utilization);
            if t.auto_handoff_off {
                text.push_str(" no auto");
            }
            (text, style)
        }
        None => ("n/a".to_string(), theme.dim()),
    };
    let heal = match model.open_self_heal(agent.id()) {
        Some(heal) => {
            let color = match heal.phase {
                SelfHealPhase::Exhausted => Color::Red,
                _ => Color::Yellow,
            };
            (
                format!(
                    "{} {}/{}",
                    phase_label(heal.phase),
                    heal.attempts,
                    heal.max_attempts
                ),
                theme.fg(color),
            )
        }
        None => ("-".to_string(), theme.dim()),
    };
    let compute = agent.compute();
    vec![
        (one_line(agent.id()), plain),
        (role(model, agent), plain),
        (
            one_line(&format!(
                "{}/{} [{}]",
                compute.cli, compute.model, compute.effort
            )),
            plain,
        ),
        (agent.status().to_string().replace('_', " "), plain),
        (gauge, gauge_style),
        (
            telemetry.map_or("-".into(), |t| count(t.usage.billed_tokens())),
            plain,
        ),
        (
            telemetry.map_or("-".into(), |t| format!("${:.2}", t.usage.cost_usd)),
            plain,
        ),
        (model.handoffs(agent).to_string(), plain),
        heal,
    ]
}

fn role(model: &Model, agent: AgentRow) -> String {
    match agent {
        AgentRow::Known(agent) => agent.role.to_string(),
        AgentRow::Restored(telemetry) => model
            .workspace(&telemetry.workspace_id)
            .map_or("-".to_string(), |w| w.role.to_string()),
    }
}

/// Bar and percentage; `!` marks the warn threshold and `!!` the compact threshold.
fn gauge(model: &Model, theme: Theme, agent_id: &str, utilization: f64) -> (String, Style) {
    const CELLS: usize = 8;
    let (warn, compact) = model.thresholds(agent_id);
    let (mark, color) = if utilization >= compact {
        ("!!", Color::Red)
    } else if utilization >= warn {
        ("!", Color::Yellow)
    } else {
        ("", Color::Green)
    };
    let filled = ((utilization.clamp(0.0, 1.0) * CELLS as f64).round() as usize).min(CELLS);
    let bar = theme.pick("█", "#").repeat(filled) + &theme.pick("░", ".").repeat(CELLS - filled);
    (
        format!("{bar} {:.0}%{mark}", utilization * 100.0),
        theme.fg(color),
    )
}

fn phase_label(phase: SelfHealPhase) -> &'static str {
    match phase {
        SelfHealPhase::AwaitingFix => "awaiting fix",
        SelfHealPhase::Healed => "healed",
        SelfHealPhase::Exhausted => "exhausted",
    }
}

// --- State DAG -----------------------------------------------------------------------------

fn draw_dag(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let focused = model.focus == Panel::Dag;
    let nodes = &model.snapshot.nodes;
    let total = model.snapshot.nodes_total;
    let title = if total > nodes.len() {
        format!("State DAG (newest {} of {total})", nodes.len())
    } else {
        format!("State DAG ({total})")
    };
    let content = inner(area);
    let width = usize::from(content.width);
    if nodes.is_empty() {
        let text = "No states yet. Every checkpoint an agent takes appears here; take one by hand \
                    with `rly checkpoint <workspace> -m \"<summary>\" --ready`.";
        let lines = plain_lines(text, width, theme.dim());
        draw_panel(theme, frame, area, &title, focused, lines);
        return;
    }

    let rows = graph::layout(nodes);
    let selected = model.state_index();
    let shown = &rows[window(rows.len(), usize::from(content.height), selected)];
    let links = |row: &graph::GraphRow| {
        let (symbol, _) = theme.verification(&nodes[row.index].verification);
        row.text(symbol, theme.ascii)
    };
    let graph_width = shown
        .iter()
        .map(|row| links(row).chars().count())
        .max()
        .unwrap_or(0)
        .min((width / 4).max(1));
    let full_labels = width >= 64;
    let workspace_width = shown
        .iter()
        .map(|row| text_width(model.workspace_name(&nodes[row.index].workspace_id)))
        .max()
        .unwrap_or(0)
        .min(if full_labels { 14 } else { 8 });

    let lines = shown
        .iter()
        .map(|row| {
            let node = &nodes[row.index];
            let (_, style) = theme.verification(&node.verification);
            let label = status_label(&node.verification, full_labels);
            let label_width = if full_labels { 20 } else { 11 };
            let mut intent = String::new();
            if node.handoff_id.is_some() {
                intent.push_str("[HANDOFF] ");
            }
            if row.parent_missing {
                intent.push_str("[older parent not shown] ");
            }
            intent.push_str(&one_line(&node.intent));
            let workspace = one_line(model.workspace_name(&node.workspace_id));
            let mut spans = vec![
                Span::styled(
                    pad(&theme.fit(&links(row), graph_width), graph_width + 1),
                    style,
                ),
                Span::raw(pad(short_id(&node.id), 13)),
                Span::styled(pad(label, label_width), style),
                Span::styled(pad(&age(model.now_ms, node.timestamp_ms), 4), theme.dim()),
                Span::raw(pad(
                    &theme.fit(&workspace, workspace_width),
                    workspace_width + 1,
                )),
            ];
            let used: usize = spans.iter().map(Span::width).sum::<usize>() + 2;
            spans.push(Span::raw(theme.fit(&intent, width.saturating_sub(used))));
            let is_selected = nodes.len() - 1 - row.index == selected;
            row_line(spans, is_selected, focused)
        })
        .collect();
    draw_panel(theme, frame, area, &title, focused, lines);
}

fn status_label(state: &VerificationState, full: bool) -> &'static str {
    match state {
        VerificationState::Integrated(_) if !full => "INTEGRATED",
        other => other.status_label(),
    }
}

// --- Shadow Gate ---------------------------------------------------------------------------

/// The setting an error of a confined verification command names (`rly-gate`, `sandbox.rs`).
const SANDBOX_OFF: &str = "sandbox = \"off\"";

/// When `rlyd` runs the gate again after an error.
fn gate_retry(model: &Model, failed: &GateRunError) -> String {
    match failed.next_attempt_at_ms {
        Some(at) if at > model.now_ms => format!("retry in {}", age(at, model.now_ms)),
        Some(_) => "retry due".to_string(),
        None => "no retry planned".to_string(),
    }
}

/// Why the queue has no verdicts: a line, and the way out of a confined run if the line lost it.
/// The detail of a queued state has the whole error.
fn gate_error_lines(
    model: &Model,
    theme: Theme,
    failed: &GateRunError,
    width: usize,
) -> Vec<Line<'static>> {
    let style = theme.fg(Color::Yellow);
    let error = one_line(&failed.error);
    let text = format!(
        "No verdict, gate error x{}, {}: {error}",
        failed.attempts,
        gate_retry(model, failed)
    );
    let shown = theme.fit(&text, width);
    let hint_lost = error.contains(SANDBOX_OFF) && !shown.contains(SANDBOX_OFF);
    let mut lines = vec![Line::styled(shown, style)];
    if hint_lost {
        // One line: a small panel has room for four, and one of them is the queue's.
        let setting = format!("[verification] {SANDBOX_OFF}");
        let hint = [format!("relay.toml: {setting}"), setting]
            .into_iter()
            .find(|hint| text_width(hint) <= width)
            .unwrap_or_else(|| SANDBOX_OFF.to_string());
        lines.push(Line::styled(hint, style));
    }
    lines
}

/// The newest failed re-verification. It is the verdict of no state, so no row shows it.
fn reverification_line(model: &Model, theme: Theme, width: usize) -> Option<Line<'static>> {
    let notes = model.snapshot.status.gate.reverifications.iter();
    let failed: Vec<_> = notes.filter(|note| !note.passed).collect();
    let newest = failed.iter().max_by_key(|note| note.finished_at_ms)?;
    let more = match failed.len() {
        1 => String::new(),
        several => format!(" (+{} more)", several - 1),
    };
    // The verdict comes first: a narrow panel cuts the rest off.
    let text = one_line(&format!(
        "Re-verify FAILED: {}{more}: {}",
        newest.target_branch, newest.summary
    ));
    Some(Line::styled(theme.fit(&text, width), theme.fg(Color::Red)))
}

fn draw_gate(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let focused = model.focus == Panel::Gate;
    let gate = &model.snapshot.status.gate;
    let title = format!(
        "Shadow Gate: {} queued, {} failed, {} conflicts",
        gate.queued_nodes.len(),
        gate.failed_nodes.len(),
        gate.conflict_nodes.len()
    );
    let content = inner(area);
    let width = usize::from(content.width);
    let activity = &model.snapshot.gate_activity;
    let running = if activity.running {
        let ids: Vec<_> = activity.state_ids.iter().map(|id| short_id(id)).collect();
        let since = activity
            .started_at_ms
            .map(|at| format!(" for {}", age(model.now_ms, at)))
            .unwrap_or_default();
        let text = format!("RUNNING{since}: {}", ids.join(", "));
        Line::styled(theme.fit(&text, width), theme.fg(Color::Yellow))
    } else {
        Line::styled("Idle", theme.dim())
    };

    let mut above = vec![running];
    if let Some(failed) = &gate.run_error {
        above.extend(gate_error_lines(model, theme, failed, width));
    }
    // The panel keeps a row for the queue.
    if above.len() + 1 < usize::from(content.height) {
        above.extend(reverification_line(model, theme, width));
    }

    let rows = model.gate_rows();
    let mut lines = Vec::new();
    if rows.is_empty() {
        let text = "Nothing is queued and nothing failed. Checkpoints marked ready are verified \
                    here before they can be promoted.";
        lines.extend(plain_lines(text, width, theme.dim()));
    } else {
        let selected = model.gate_index();
        let visible = usize::from(content.height).saturating_sub(above.len());
        for at in window(rows.len(), visible, selected) {
            let node = rows[at];
            let (symbol, style) = theme.verification(&node.verification);
            let place = if at < gate.queued_nodes.len() {
                format!("{}. ", at + 1)
            } else {
                String::new()
            };
            let (who, what) = match node.verification.report() {
                Some(report) => (
                    report
                        .blamed_workspace_id
                        .as_deref()
                        .map_or("blamed: nobody".to_string(), |id| {
                            format!("blamed: {}", model.workspace_name(id))
                        }),
                    &report.summary,
                ),
                None => (
                    model.workspace_name(&node.workspace_id).to_string(),
                    &node.intent,
                ),
            };
            let head = format!(
                "{place}{symbol} {} {} ",
                short_id(&node.id),
                status_label(&node.verification, false)
            );
            let rest = one_line(&format!("{who}  {what}"));
            let left = width.saturating_sub(text_width(&head) + 2);
            let spans = vec![Span::styled(head, style), Span::raw(theme.fit(&rest, left))];
            lines.push(row_line(spans, at == selected, focused));
        }
    }
    above.extend(lines);
    draw_panel(theme, frame, area, &title, focused, above);
}

// --- Detail --------------------------------------------------------------------------------

/// The selected row in words: facts first, then the verification output.
struct DetailText {
    title: String,
    facts: Vec<Line<'static>>,
    report: Vec<String>,
}

impl DetailText {
    fn lines(&self) -> usize {
        self.facts.len() + self.report.len()
    }
}

fn detail_text(model: &Model, theme: Theme, width: usize) -> DetailText {
    match model.selected() {
        Selected::Agent(agent) => agent_detail(model, theme, agent, width),
        Selected::State(node) => {
            let full = model.full_state.as_ref().filter(|full| {
                // A shortened copy that has moved on to another status is the better one.
                full.id == node.id
                    && full.verification.status_label() == node.verification.status_label()
            });
            state_detail(model, theme, full.unwrap_or(node), width)
        }
        Selected::Approval(approval) => approval_detail(model, theme, approval, width),
        Selected::Nothing => DetailText {
            title: "Detail".to_string(),
            facts: plain_lines("Nothing is selected in this panel.", width, theme.dim()),
            report: Vec::new(),
        },
    }
}

struct Facts {
    theme: Theme,
    width: usize,
    lines: Vec<Line<'static>>,
}

impl Facts {
    fn new(theme: Theme, width: usize) -> Self {
        Self {
            theme,
            width,
            lines: Vec::new(),
        }
    }

    fn add(&mut self, label: &str, value: impl AsRef<str>) {
        self.styled(label, value, Style::new());
    }

    fn styled(&mut self, label: &str, value: impl AsRef<str>, style: Style) {
        let label = format!("{label}: ");
        // The label takes part in the wrapping and is then styled on its own.
        for (at, line) in wrap(&format!("{label}{}", value.as_ref()), self.width)
            .into_iter()
            .enumerate()
        {
            self.lines.push(match line.strip_prefix(label.as_str()) {
                Some(value) if at == 0 => Line::from(vec![
                    Span::styled(label.clone(), self.theme.dim()),
                    Span::styled(value.to_string(), style),
                ]),
                _ => Line::styled(line, style),
            });
        }
    }
}

fn state_detail(model: &Model, theme: Theme, node: &StateNode, width: usize) -> DetailText {
    let mut facts = Facts::new(theme, width);
    let (_, style) = theme.verification(&node.verification);
    facts.styled("status", node.verification.status_label(), style);
    if let Some(failed) = &model.snapshot.status.gate.run_error {
        // Without ids the run did not get as far as the queue.
        let concerned = failed.state_ids.is_empty() || failed.state_ids.contains(&node.id);
        if concerned && node.verification == VerificationState::Queued {
            facts.add(
                "no verdict",
                format!(
                    "the last gate run ended in an error, which says nothing about the code \
                     ({} in a row, {})",
                    failed.attempts,
                    gate_retry(model, failed)
                ),
            );
            facts.styled("gate error", failed.error.trim(), theme.fg(Color::Yellow));
        }
    }
    let report = node.verification.report();
    if let Some(report) = report {
        if let Some(blamed) = &report.blamed_workspace_id {
            facts.add("blamed", model.workspace_name(blamed));
        }
        facts.add("summary", &report.summary);
        for conflict in &report.conflicts {
            facts.add(
                "conflict",
                format!("{}: {}", conflict.file_path, conflict.message),
            );
        }
    }
    facts.add("intent", &node.intent);
    facts.add(
        "workspace",
        format!(
            "{} (agent {}, {})",
            model.workspace_name(&node.workspace_id),
            node.agent_id,
            node.role
        ),
    );
    let compute = &node.compute;
    facts.add(
        "compute",
        format!("{}/{} [{}]", compute.cli, compute.model, compute.effort),
    );
    facts.add(
        "taken",
        format!("{} ago", age(model.now_ms, node.timestamp_ms)),
    );
    if let Some(handoff) = &node.handoff_id {
        facts.add("handoff", handoff);
    }
    let parents = if node.parents.is_empty() {
        "none".to_string()
    } else {
        node.parents.join(", ")
    };
    facts.add("parents", parents);
    facts.add("tree", &node.git_tree_sha);
    if !node.touched_symbols.is_empty() {
        let symbols: Vec<_> = node
            .touched_symbols
            .iter()
            .map(|s| format!("{} ({})", s.symbol_name, s.file_path))
            .collect();
        facts.add("symbols", symbols.join(", "));
    }

    let mut output = Vec::new();
    if let Some(report) = report {
        facts.add(
            "command",
            format!(
                "{} (exit code {}, {:.1} s)",
                report.command,
                report.exit_code,
                report.duration_ms as f64 / 1000.0
            ),
        );
        for (name, text) in [("stdout", &report.stdout), ("stderr", &report.stderr)] {
            if !text.trim().is_empty() {
                output.push(format!("--- {name} ---"));
                output.extend(wrap(&report_tail(text), width));
            }
        }
    }
    DetailText {
        title: format!("State {}", node.id),
        facts: facts.lines,
        report: output,
    }
}

fn report_tail(text: &str) -> String {
    let text = text.trim_end();
    let mut start = text.len().saturating_sub(DETAIL_REPORT_BYTES);
    if start == 0 {
        return text.to_string();
    }
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[... {start} earlier bytes not shown ...]\n{}",
        &text[start..]
    )
}

fn agent_detail(model: &Model, theme: Theme, agent: AgentRow, width: usize) -> DetailText {
    let mut facts = Facts::new(theme, width);
    let id = agent.id().as_str();
    let known = match agent {
        AgentRow::Known(agent) => Some(agent),
        AgentRow::Restored(_) => None,
    };
    let process = match known {
        None => "not started since rlyd was".to_string(),
        Some(agent) => agent
            .pid
            .map_or("pid none".to_string(), |pid| format!("pid {pid}")),
    };
    let status = agent.status().to_string().replace('_', " ");
    facts.add("status", format!("{status} ({process})"));
    if let Some(activity) = model.activity.get(id) {
        facts.add(
            "last activity",
            format!(
                "{} ago: {}",
                age(model.now_ms, activity.at_ms),
                one_line(&activity.text)
            ),
        );
    }
    if let Some(heal) = model.open_self_heal(id) {
        let mut text = format!(
            "{}, attempt {} of {}",
            phase_label(heal.phase),
            heal.attempts,
            heal.max_attempts
        );
        if let Some(diagnostic) = &heal.last_diagnostic {
            text.push_str(&format!(": {}", diagnostic.summary));
        }
        facts.styled("self-heal", text, theme.fg(Color::Yellow));
    }
    let compute = agent.compute();
    facts.add(
        "compute",
        format!("{}/{} [{}]", compute.cli, compute.model, compute.effort),
    );
    match model.telemetry(id) {
        Some(t) => {
            let (gauge, style) = gauge(model, theme, id, t.utilization);
            let (warn, compact) = model.thresholds(id);
            facts.styled(
                "context",
                format!(
                    "{gauge} (warn {:.0}%, compact {:.0}%)",
                    warn * 100.0,
                    compact * 100.0
                ),
                style,
            );
            if t.auto_handoff_off {
                facts.styled("no auto", AUTO_HANDOFF_OFF, theme.fg(Color::Yellow));
            }
            let usage = &t.usage;
            facts.add(
                "billed",
                format!(
                    "{} tokens (in {}, out {}, cache read {}, cache write {}), ${:.4}",
                    count(usage.billed_tokens()),
                    count(usage.input_tokens),
                    count(usage.output_tokens),
                    count(usage.cache_read_tokens),
                    count(usage.cache_write_tokens),
                    usage.cost_usd
                ),
            );
            facts.add("gate failures", t.consecutive_gate_failures.to_string());
        }
        None => facts.add("telemetry", "none reported yet"),
    }
    facts.add("handoffs", model.handoffs(agent).to_string());
    let leases = &model.snapshot.leases;
    let held = leases.iter().filter(|l| l.agent_id == id).count();
    facts.add("soft leases", held.to_string());
    facts.add("workspace", model.workspace_name(agent.workspace_id()));
    let recorded = || model.workspace(agent.workspace_id()).map(|w| &w.path);
    if let Some(path) = known.map(|a| &a.workspace_path).or_else(recorded) {
        facts.add("path", path.display().to_string());
    }
    if let Some(session) = known.and_then(|a| a.session_id.as_ref()) {
        facts.add("session", session);
    }
    DetailText {
        title: format!("Agent {id}"),
        facts: facts.lines,
        report: Vec::new(),
    }
}

fn approval_detail(
    model: &Model,
    theme: Theme,
    approval: &PendingApproval,
    width: usize,
) -> DetailText {
    let mut facts = Facts::new(theme, width);
    facts.add("request", approval_kind(approval.kind));
    facts.add("agent", &approval.agent_id);
    facts.add("reason", &approval.reason);
    if let Some(compute) = &approval.requested_compute {
        facts.add(
            "compute",
            format!("{}/{} [{}]", compute.cli, compute.model, compute.effort),
        );
    }
    facts.add("waiting for", age(model.now_ms, approval.created_at_ms));
    DetailText {
        title: format!("Approval {}", approval.id),
        facts: facts.lines,
        report: Vec::new(),
    }
}

fn draw_detail_pane(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let content = inner(area);
    let height = usize::from(content.height);
    let detail = detail_text(model, theme, usize::from(content.width));
    // The end of the output holds the error, so it gets up to half of the pane.
    let report_rows = height
        .saturating_sub(detail.facts.len())
        .max(height / 2)
        .min(detail.report.len());
    let mut lines = detail.facts;
    lines.truncate(height - report_rows);
    let tail = detail.report.len() - report_rows;
    lines.extend(detail.report.into_iter().skip(tail).map(Line::raw));
    draw_panel(theme, frame, area, &detail.title, false, lines);
}

// --- Approvals and alerts ------------------------------------------------------------------

fn draw_approvals(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let focused = model.focus == Panel::Approvals;
    let approvals = model.approvals();
    let title = format!(
        "Approvals ({}) and alerts ({})",
        approvals.len(),
        model.alerts.len()
    );
    let content = inner(area);
    let width = usize::from(content.width);
    let height = usize::from(content.height);
    let mut lines = Vec::new();
    // Approvals wait for the operator, so they come first; one row stays for the newest alert.
    let alert_rows = model
        .alerts
        .len()
        .min(height.saturating_sub(approvals.len()).max(1));
    let selected = model.approval_index();
    let approval_rows = height.saturating_sub(alert_rows).max(1);
    for at in window(approvals.len(), approval_rows, selected) {
        let approval = approvals[at];
        let text = one_line(&format!(
            "{} for {}: {} ({} ago)",
            approval_kind(approval.kind),
            approval.agent_id,
            approval.reason,
            age(model.now_ms, approval.created_at_ms)
        ));
        let label = "APPROVE? ";
        let left = width.saturating_sub(label.len() + 2);
        let spans = vec![
            Span::styled(label, theme.fg(Color::Yellow)),
            Span::raw(theme.fit(&text, left)),
        ];
        lines.push(row_line(spans, at == selected, focused));
    }
    for alert in model.alerts.iter().rev().take(alert_rows) {
        let text = one_line(&format!(
            "ALERT {} ago to {}: {}",
            age(model.now_ms, alert.timestamp_ms),
            alert.target_agent_id,
            alert.message
        ));
        lines.push(Line::styled(
            theme.fit(&format!("  {text}"), width),
            theme.fg(Color::Magenta),
        ));
    }
    if lines.is_empty() {
        let text = "No approvals are waiting and no soft-lease alerts were sent.";
        lines = plain_lines(text, width, theme.dim());
    }
    draw_panel(theme, frame, area, &title, focused, lines);
}

// --- Bottom lines --------------------------------------------------------------------------

fn message_lines(model: &Model, theme: Theme, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let width = usize::from(width);
    for action in &model.in_flight {
        let what = action.describe();
        let text = format!("Working: {what} ...");
        lines.extend(plain_lines(&text, width, theme.fg(Color::Yellow)));
    }
    if let Some(message) = &model.message {
        let (text, style) = if message.is_error {
            (format!("ERROR: {}", message.text), theme.fg(Color::Red))
        } else {
            (message.text.clone(), theme.fg(Color::Green))
        };
        lines.extend(plain_lines(&text, width, style));
    }
    lines
}

fn draw_message(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let lines = message_lines(model, theme, area.width);
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_status(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let (connection, color) = match model.connection {
        Connection::OneShot => ("SNAPSHOT".to_string(), Color::Cyan),
        Connection::Connecting => ("CONNECTING".to_string(), Color::Yellow),
        Connection::Live => ("LIVE".to_string(), Color::Green),
        Connection::Disconnected { attempt } => (
            format!("DISCONNECTED, reconnecting (attempt {attempt})"),
            Color::Red,
        ),
    };
    let status = &model.snapshot.status;
    let mode = match status.governance_mode {
        GovernanceMode::Autonomous => "autonomous",
        GovernanceMode::Supervised => "supervised",
    };
    let team = status.active_team.as_deref().unwrap_or("no team");
    let rest = one_line(&format!(
        "rlyd pid {} port {} | {team}, {mode} | promotes to {}",
        status.pid, status.port, model.snapshot.promote_target_branch
    ));
    let left = usize::from(area.width).saturating_sub(connection.len());
    let line = Line::from(vec![
        Span::styled(connection, theme.fg(color).add_modifier(Modifier::BOLD)),
        Span::raw(theme.fit(&format!(" | {rest}"), left)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_hints(model: &Model, theme: Theme, frame: &mut Frame, area: Rect) {
    let panel = match model.focus {
        Panel::Agents => "h handoff  e compute  a attach  g gate  p promote",
        Panel::Dag => "p promote  g gate",
        Panel::Gate => "g run the gate  p promote",
        Panel::Approvals => "y approve  n reject",
    };
    let text = format!("{panel}  |  Tab panel  Enter detail  r refresh  ? help  q quit");
    let line = Line::styled(theme.fit(&text, usize::from(area.width)), theme.dim());
    frame.render_widget(Paragraph::new(line), area);
}

// --- Modals --------------------------------------------------------------------------------

fn draw_modal(model: &Model, modal: &Modal, theme: Theme, frame: &mut Frame, area: Rect) {
    let (title, text) = match modal {
        Modal::Detail { scroll } => {
            let content = inner(area);
            let detail = detail_text(model, theme, usize::from(content.width));
            let title = format!("{} (Esc closes, j/k scroll)", detail.title);
            let mut lines = detail.facts;
            lines.extend(detail.report.into_iter().map(Line::raw));
            lines.drain(..(*scroll).min(lines.len()));
            frame.render_widget(Clear, area);
            draw_panel(theme, frame, area, &title, true, lines);
            return;
        }
        Modal::Help => ("Keys".to_string(), KEYS_HELP.to_string()),
        Modal::Confirm(action) => (
            "Confirm".to_string(),
            format!("{}?\n\nEnter = yes, Esc = no", action.describe()),
        ),
        Modal::PromoteScope {
            workspace: (_, name),
            target_branch,
        } => (
            format!("Promote to {target_branch}"),
            format!("w = only workspace {name}\na = everything verified\n\nEsc = cancel"),
        ),
        Modal::Compute(form) => (format!("Compute of {}", form.agent_id), form_text(form)),
    };
    let widest = text.lines().map(text_width).max().unwrap_or(0);
    let width = area
        .width
        .min(u16::try_from(widest + 4).unwrap_or(u16::MAX).clamp(30, 90));
    let lines = plain_lines(
        &text,
        usize::from(inner(Rect::new(0, 0, width, 3)).width),
        Style::new(),
    );
    let height = area
        .height
        .min(u16::try_from(lines.len() + 2).unwrap_or(u16::MAX));
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    draw_panel(theme, frame, rect, &title, true, lines);
}

fn form_text(form: &ComputeForm) -> String {
    let effort = format!("< {} >", form.effort);
    let mut text = String::new();
    for (at, (label, value)) in [
        ("CLI   ", form.cli.as_str()),
        ("Model ", form.model.as_str()),
        ("Effort", effort.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        let (marker, cursor) = match (at == form.field, at) {
            (true, 0 | 1) => (">", "_"),
            (true, _) => (">", ""),
            _ => (" ", ""),
        };
        text.push_str(&format!("{marker} {label}  {value}{cursor}\n"));
    }
    text + "\nTab = next field, Left/Right = effort\nEnter = continue, Esc = cancel"
}

// --- Text helpers --------------------------------------------------------------------------

fn text_width(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        Span::raw(text).width()
    }
}

fn char_width(ch: char) -> usize {
    if ch.is_ascii() {
        1
    } else {
        Span::raw(ch.encode_utf8(&mut [0; 4]) as &str).width()
    }
}

/// `text` in at most `width` cells, ending in `ellipsis` when something was cut.
fn fit(text: &str, width: usize, ellipsis: &str) -> String {
    if text_width(text) <= width {
        return text.to_string();
    }
    let mut left = width.saturating_sub(1);
    let mut out = String::new();
    for ch in text.chars() {
        let w = char_width(ch);
        if w > left {
            break;
        }
        left -= w;
        out.push(ch);
    }
    if width > 0 {
        out.push_str(ellipsis);
    }
    out
}

fn pad(text: &str, width: usize) -> String {
    let missing = width.saturating_sub(text_width(text));
    format!("{text}{}", " ".repeat(missing))
}

/// Text from agents and tools without terminal escape sequences and control characters.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                if chars.next_if_eq(&'[').is_some() {
                    // A control sequence ends with its first byte in `@`..=`~`.
                    chars.by_ref().find(|c| ('@'..='~').contains(c));
                }
            }
            '\t' => out.push_str("    "),
            '\n' => out.push('\n'),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn one_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lines of at most `width` cells, broken at spaces where possible.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in clean(text).lines() {
        let mut rest = line;
        while text_width(rest) > width {
            let mut used = 0;
            let mut cut = 0;
            let mut space = None;
            for (at, ch) in rest.char_indices() {
                if ch == ' ' && at > 0 {
                    space = Some(at);
                }
                used += char_width(ch);
                if used > width {
                    break;
                }
                cut = at + ch.len_utf8();
            }
            // A character wider than the line still has to go somewhere.
            if cut == 0 {
                cut = rest.chars().next().map_or(rest.len(), char::len_utf8);
            }
            let at = space.unwrap_or(cut);
            out.push(rest[..at].to_string());
            rest = &rest[at..];
            rest = rest.strip_prefix(' ').unwrap_or(rest);
        }
        if !rest.is_empty() || line.is_empty() {
            out.push(rest.to_string());
        }
    }
    out
}

fn count(value: u64) -> String {
    match value {
        0..=999 => value.to_string(),
        1_000..=999_999 => format!("{:.1}k", value as f64 / 1e3),
        _ => format!("{:.1}M", value as f64 / 1e6),
    }
}

fn age(now_ms: u64, then_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::fixture::{busy_model, empty_snapshot, fetched, NOW_MS};
    use crate::tui::model::{Action, Message};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    const UNICODE: Theme = Theme {
        ascii: false,
        color: true,
    };
    const ASCII: Theme = Theme {
        ascii: true,
        color: false,
    };
    const SIZES: [(u16, u16); 8] = [
        (120, 40),
        (80, 24),
        (79, 23),
        (60, 16),
        (40, 10),
        (3, 3),
        (1, 1),
        (200, 2),
    ];

    fn render_buffer(model: &Model, theme: Theme, (width, height): (u16, u16)) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(model, theme, frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn render(model: &Model, theme: Theme, size: (u16, u16)) -> String {
        buffer_text(&render_buffer(model, theme, size))
    }

    #[track_caller]
    fn assert_shows(text: &str, expected: &[&str]) {
        for part in expected {
            assert!(text.contains(part), "`{part}` is missing in:\n{text}");
        }
    }

    fn all_modals() -> Vec<Modal> {
        vec![
            Modal::Help,
            Modal::Detail { scroll: 0 },
            Modal::Detail { scroll: 9999 },
            Modal::Confirm(Action::GateRun),
            Modal::PromoteScope {
                workspace: ("ws-a".to_string(), "tree-a".to_string()),
                target_branch: "main".to_string(),
            },
            Modal::Compute(ComputeForm {
                agent_id: "worker-a".to_string(),
                cli: "claude".to_string(),
                model: "haiku".to_string(),
                effort: rly_core::EffortLevel::Low,
                field: 1,
            }),
        ]
    }

    #[test]
    fn an_agent_that_is_only_remembered_is_a_stopped_row_with_its_totals() {
        let mut model = busy_model();
        for telemetry in &mut model.snapshot.status.telemetry {
            telemetry.handoff_count = 7;
        }
        // The runtime's count starts at 0 with every `rlyd`; its telemetry does not.
        assert_eq!(model.snapshot.status.agents[0].handoff_count, 1);
        model.snapshot.status.agents.pop();
        model.move_selection(1);
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(&text, &["Agents (2)", "not started since rlyd was"]);
        for (id, status) in [("worker-a", "running"), ("worker-b", "stopped")] {
            let row = text.lines().find(|line| line.contains(id)).unwrap();
            assert_shows(
                row,
                &["worker ", "claude/haiku [low]", status, "1.2M", " 7 "],
            );
        }
    }

    #[test]
    fn full_size_shows_every_panel() {
        let mut model = busy_model();
        model.focus = Panel::Dag;
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(
            &text,
            &[
                // Agents
                "worker-a",
                "worker-b",
                "claude/haiku [low]",
                "72%!",
                "90%!!",
                "1.2M",
                "$1.25",
                "awaiting fix 2/3",
                // DAG with a fork and a handoff
                "◌   01JSTATEAAA3 QUEUED",
                "│ ✗ 01JSTATEBBB1 FAILED",
                "○ │ 01JSTATEAAA2 UNVERIFIED",
                "[HANDOFF]",
                "●─╯ 01JSTATEAAA1 VERIFIED_INTEGRATED",
                "tree-b",
                // Gate
                "RUNNING for 12s: 01JSTATEAAA3",
                "1. ◌ 01JSTATEAAA3 QUEUED",
                "blamed: tree-b",
                // Detail of the newest state
                "State 01JSTATEAAA3",
                // Approvals, alerts and status
                "> APPROVE? context handoff for worker-b: context at 90%",
                "ALERT 5s ago to worker-b",
                "LIVE | rlyd pid 4242 port 7501 | squad, supervised | promotes to main",
                "p promote",
            ],
        );
    }

    #[test]
    fn smaller_sizes_drop_the_detail_pane_first_and_then_all_but_the_focus() {
        let mut model = busy_model();
        let text = render(&model, UNICODE, (80, 24));
        assert_shows(
            &text,
            &[
                "worker-a",
                "State DAG",
                "INTEGRATED",
                "Shadow Gate",
                "Agent worker-a",
                "APPROVE?",
                "LIVE",
            ],
        );
        let text = render(&model, UNICODE, (79, 23));
        assert_shows(&text, &["State DAG", "Shadow Gate", "APPROVE?"]);
        assert!(!text.contains("Agent worker-a"), "{text}");

        let text = render(&model, UNICODE, (40, 10));
        assert_shows(&text, &["Agents (2)", "worker-b", "LIVE"]);
        assert!(!text.contains("State DAG"), "{text}");
        model.focus = Panel::Dag;
        assert_shows(&render(&model, UNICODE, (40, 10)), &["01JSTATEBBB1"]);
    }

    #[test]
    fn no_size_panics_whatever_is_open() {
        let mut empty = Model::new(fetched(empty_snapshot()), Connection::OneShot, NOW_MS);
        let mut busy = busy_model();
        for model in [&mut empty, &mut busy] {
            model.message = Some(Message {
                text: "long message ".repeat(50),
                is_error: true,
            });
            model.in_flight.push(Action::GateRun);
            for size in SIZES {
                for _ in 0..4 {
                    for modal in all_modals().into_iter().map(Some).chain([None]) {
                        model.modal = modal;
                        for theme in [UNICODE, ASCII] {
                            clamp_scroll(model, theme, Rect::new(0, 0, size.0, size.1));
                            render(model, theme, size);
                        }
                    }
                    model.focus = model.focus.next();
                }
            }
        }
    }

    #[test]
    fn an_empty_daemon_explains_itself() {
        let model = Model::new(fetched(empty_snapshot()), Connection::OneShot, NOW_MS);
        for size in [(120, 40), (80, 24)] {
            assert_shows(
                &render(&model, UNICODE, size),
                &[
                    "No agents are running",
                    "No states yet",
                    "Idle",
                    "Nothing is queued",
                    "No approvals are waiting",
                    "no team, autonomous",
                    "SNAPSHOT",
                ],
            );
        }
    }

    #[test]
    fn ascii_theme_prints_only_ascii() {
        let mut model = busy_model();
        for modal in all_modals().into_iter().map(Some).chain([None]) {
            model.modal = modal;
            let text = render(&model, ASCII, (80, 24));
            assert!(text.is_ascii(), "{text}");
        }
        model.focus = Panel::Dag;
        let text = render(&model, ASCII, (120, 40));
        assert_shows(&text, &["*-+ 01JSTATEAAA1", "| x 01JSTATEBBB1"]);
    }

    #[test]
    fn without_color_no_cell_has_one() {
        let mut model = busy_model();
        for modal in all_modals().into_iter().map(Some).chain([None]) {
            model.modal = modal;
            let buffer = render_buffer(&model, ASCII, (120, 40));
            for cell in &buffer.content {
                assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
            }
        }
        let buffer = render_buffer(&model, UNICODE, (120, 40));
        assert!(buffer.content.iter().any(|cell| cell.fg == Color::Red));
    }

    #[test]
    fn a_gate_run_that_ended_in_an_error_is_shown_at_the_queue() {
        let mut model = busy_model();
        model.focus = Panel::Gate;
        model.snapshot.gate_activity = Default::default();
        let queued = model.gate_rows()[0].id.clone();
        model.snapshot.status.gate.run_error = Some(GateRunError {
            error: "Git error: shadow lock\ntimed out".to_string(),
            state_ids: vec![queued],
            attempts: 2,
            failed_at_ms: NOW_MS - 1_000,
            next_attempt_at_ms: Some(NOW_MS + 30_000),
        });
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(
            &text,
            &[
                "Idle",
                "No verdict, gate error x2, retry in 30s: Git ",
                "1. ◌ 01JSTATEAAA3 QUEUED",
                // Detail of the queued state
                "no verdict: the last gate run ended",
                "gate error: Git error: shadow lock",
                "timed out",
            ],
        );
        assert!(!text.contains("relay.toml"), "{text}");

        // The hint is at the end of a long error and must not be cut off with it.
        let failed = model.snapshot.status.gate.run_error.as_mut().unwrap();
        failed.error = format!(
            "Relay: this command ran confined. {}Set `[verification] sandbox = \"off\"` in \
             relay.toml.",
            "It can write only here. ".repeat(20)
        );
        let setting = "[verification] sandbox = \"off\"";
        for (size, hint) in [
            ((120, 40), "relay.toml: [verification] sandbox = \"off\""),
            ((80, 24), setting),
            ((60, 16), "sandbox = \"off\""),
            ((40, 10), setting),
        ] {
            for theme in [UNICODE, ASCII] {
                let text = render(&model, theme, size);
                assert_shows(&text, &["No verdict", hint, "> 1. "]);
            }
        }
        for size in SIZES {
            render(&model, UNICODE, size);
        }

        let failed = model.snapshot.status.gate.run_error.as_mut().unwrap();
        failed.next_attempt_at_ms = None;
        assert_shows(
            &render(&model, UNICODE, (120, 40)),
            &["gate error x2, no retry planned"],
        );

        // A state with a verdict does not get the error of the run after it.
        model.move_selection(1);
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(&text, &["State 01JSTATEBBB1"]);
        assert!(!text.contains("gate error: "), "{text}");
    }

    /// `KNOWN-LIMITS.md` 2.12.
    #[test]
    fn a_failed_reverification_is_shown_in_the_gate_panel() {
        let mut model = busy_model();
        model.focus = Panel::Gate;
        let note = |target: &str, passed: bool, at: u64| rly_core::ReverificationNote {
            target_branch: target.to_string(),
            state_ids: vec!["01JSTATEAAA1".to_string()],
            passed,
            summary: format!("{target}: exit 1"),
            finished_at_ms: at,
        };
        model.snapshot.status.gate.reverifications = vec![note("main", true, 9)];
        let text = render(&model, UNICODE, (120, 40));
        assert!(!text.contains("Re-verify"), "{text}");

        let notes = &mut model.snapshot.status.gate.reverifications;
        notes.extend([note("next", false, 5), note("release", false, 7)]);
        for size in [(120, 40), (80, 24), (60, 16)] {
            let text = render(&model, UNICODE, size);
            assert_shows(&text, &["Re-verify FAILED: ", "> 1. "]);
        }
        let text = render(&model, UNICODE, (200, 40));
        assert_shows(&text, &["FAILED: release (+1 more): release: exit 1"]);
        for size in SIZES {
            render(&model, ASCII, size);
        }
    }

    /// `KNOWN-LIMITS.md` 5.4.
    #[test]
    fn an_agent_without_automatic_handoff_says_so_on_its_line() {
        let mut model = busy_model();
        let text = render(&model, UNICODE, (120, 40));
        assert!(!text.contains("no auto"), "{text}");

        model.snapshot.status.telemetry[1].auto_handoff_off = true;
        model.move_selection(1);
        for size in [(120, 40), (80, 24), (60, 16)] {
            let text = render(&model, UNICODE, size);
            let row = |id: &str| text.lines().find(|line| line.contains(id)).unwrap();
            assert_shows(row("worker-b"), &["90%!! no auto"]);
            assert!(!row("worker-a").contains("no auto"), "{text}");
        }
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(&text, &["no auto: automatic handoff is off"]);
    }

    #[test]
    fn detail_of_a_failed_state_ends_with_its_output() {
        let mut model = busy_model();
        model.focus = Panel::Gate;
        model.move_selection(1);
        let pane = render(&model, UNICODE, (120, 40));
        assert_shows(&pane, &["State 01JSTATEBBB1", "error[E0061]"]);

        // The full report replaces the shortened one once it was fetched.
        let mut full = model.node("01JSTATEBBB1").unwrap().clone();
        if let VerificationState::Failed(report) = &mut full.verification {
            let lines: Vec<_> = (0..100).map(|n| format!("output line {n}")).collect();
            report.stderr = lines.join("\n");
        }
        model.full_state = Some(full);
        model.modal = Some(Modal::Detail { scroll: usize::MAX });
        clamp_scroll(&mut model, UNICODE, Rect::new(0, 0, 120, 40));
        let text = render(&model, UNICODE, (120, 40));
        assert_shows(&text, &["output line 99", "output line 62"]);
        assert!(!text.contains("output line 61"), "{text}");
        assert!(!text.contains("Shadow Gate"), "it covers the screen");
    }

    #[test]
    fn messages_wrap_and_a_lost_connection_is_named() {
        let mut model = busy_model();
        let text = "Promote conflict: main moved since verification; run `rly gate run` and then \
                    promote again (promote_conflict)";
        model.message = Some(Message {
            text: text.to_string(),
            is_error: true,
        });
        model.connection = Connection::Disconnected { attempt: 3 };
        let shown = render(&model, UNICODE, (80, 24));
        assert_shows(
            &shown,
            &["ERROR: Promote conflict", "DISCONNECTED", "attempt 3"],
        );
        let joined = shown.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_shows(&joined, &[text]);
    }

    #[test]
    fn text_from_agents_cannot_control_the_terminal() {
        assert_eq!(clean("a\u{1b}[31mred\u{1b}[0m\u{7}\tb\r"), "ared    b");
        assert_eq!(one_line("two\n  lines"), "two lines");
        assert_eq!(clean("cut \u{1b}[3"), "cut ");
    }

    #[test]
    fn text_is_cut_and_wrapped_by_cell_width() {
        assert_eq!(fit("abcdef", 4, "…"), "abc…");
        assert_eq!(fit("日本語", 4, "…"), "日…");
        assert_eq!(fit("abc", 0, "…"), "");
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("日本", 1), ["日", "本"]);
        assert_eq!(wrap("a\n\nb", 5), ["a", "", "b"]);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 6, 1));
        buffer.set_string(0, 0, "日本x", Style::new());
        assert_eq!(buffer_text(&buffer), "日本x\n");
    }

    #[test]
    fn numbers_and_ages_are_short() {
        assert_eq!(count(999), "999");
        assert_eq!(count(1_234), "1.2k");
        assert_eq!(count(2_500_000), "2.5M");
        assert_eq!(age(10_000, 20_000), "0s");
        assert_eq!(age(NOW_MS, NOW_MS - 90_000), "1m");
        assert_eq!(age(NOW_MS, NOW_MS - 7_200_000), "2h");
        assert_eq!(age(NOW_MS, NOW_MS - 172_800_000), "2d");
    }

    #[test]
    fn the_window_keeps_the_selection_in_view() {
        assert_eq!(window(3, 10, 2), 0..3);
        assert_eq!(window(100, 10, 0), 0..10);
        assert_eq!(window(100, 10, 50), 45..55);
        assert_eq!(window(100, 10, 99), 90..100);
        assert_eq!(window(0, 10, 0), 0..0);
        assert_eq!(window(5, 0, 3), 3..3);
    }
}

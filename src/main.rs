use std::fs;
use std::io::{self, BufRead};
use std::path::PathBuf;

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap,
};
use ratatui::Frame;
use serde::Deserialize;

// ─── Amber CRT palette ────────────────────────────────────────────────────────
const BG: Color = Color::Black;
const AMBER: Color = Color::Rgb(255, 176, 0);
const AMBER_DIM: Color = Color::Rgb(140, 90, 0);
const AMBER_BRIGHT: Color = Color::Rgb(255, 220, 80);
const AMBER_FAINT: Color = Color::Rgb(80, 50, 0);
const SEL_BG: Color = Color::Rgb(60, 35, 0);
const TS_COLOR: Color = Color::Rgb(180, 110, 0);

// ─── Data model ───────────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    message: Option<Message>,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Blocks(Vec<Block_>),
}

#[derive(Deserialize)]
struct Block_ {
    text: Option<String>,
}

impl Content {
    fn as_text(&self) -> &str {
        match self {
            Content::Text(s) => s.as_str(),
            Content::Blocks(blocks) => blocks
                .iter()
                .find_map(|b| b.text.as_deref())
                .unwrap_or(""),
        }
    }
}

struct UserMsg {
    timestamp: String,
    text: String,
}

struct Session {
    mtime: u64,
    uuid: String,
    messages: Vec<UserMsg>, // chronological
}

impl Session {
    fn title(&self) -> &str {
        self.messages
            .first()
            .map(|m| m.text.as_str())
            .unwrap_or("<empty>")
    }
}

// ─── Loading ──────────────────────────────────────────────────────────────────

fn projects_base() -> PathBuf {
    let home = std::env::var("HOME").expect("HOME not set");
    PathBuf::from(home).join(".claude").join("projects")
}

fn path_to_project_dir(path: &str) -> String {
    path.replace('/', "-")
}

fn read_session(path: &std::path::Path) -> io::Result<Vec<UserMsg>> {
    let file = fs::File::open(path)?;
    let mut messages = Vec::new();
    for line in io::BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<Entry>(&line) {
            if entry.kind == "user" {
                if let Some(msg) = entry.message {
                    let text = msg.content.as_text().trim().to_owned();
                    if !text.is_empty() {
                        messages.push(UserMsg {
                            timestamp: entry.timestamp.unwrap_or_default(),
                            text,
                        });
                    }
                }
            }
        }
    }
    Ok(messages)
}

fn collect_sessions_from(proj_dir: &std::path::Path) -> io::Result<Vec<Session>> {
    let mut sessions = Vec::new();
    if !proj_dir.is_dir() {
        return Ok(sessions);
    }
    for fe in fs::read_dir(proj_dir)? {
        let fe = fe?;
        let name = fe.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let uuid = name.trim_end_matches(".jsonl").to_owned();
        let mtime = fe
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let messages = read_session(&fe.path())?;
        sessions.push(Session { mtime, uuid, messages });
    }
    Ok(sessions)
}

fn load_sessions(all: bool) -> io::Result<Vec<Session>> {
    let base = projects_base();
    let mut sessions = Vec::new();

    if all {
        for pe in fs::read_dir(&base)? {
            let pe = pe?;
            if pe.file_type()?.is_dir() {
                sessions.extend(collect_sessions_from(&pe.path())?);
            }
        }
    } else {
        let cwd = std::env::current_dir()?;
        let dir_name = path_to_project_dir(&cwd.to_string_lossy());
        let proj_dir = base.join(&dir_name);
        if !proj_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "No sessions for current directory.\nExpected: {}\nUse --all to show all projects.",
                    proj_dir.display()
                ),
            ));
        }
        sessions.extend(collect_sessions_from(&proj_dir)?);
    }

    sessions.sort_by(|a, b| b.mtime.cmp(&a.mtime));
    Ok(sessions)
}

// ─── Formatting ───────────────────────────────────────────────────────────────

fn fmt_ts(ts: &str) -> String {
    let s = ts.trim_end_matches('Z');
    if let Some((date, time)) = s.split_once('T') {
        let hhmm = &time[..time.len().min(5)];
        return format!("{date} {hhmm}");
    }
    ts.to_owned()
}

fn truncate(s: &str, n: usize) -> String {
    let s: String = s.chars().take(n).collect();
    s.replace('\n', " ").replace('\t', " ")
}

// ─── App state ────────────────────────────────────────────────────────────────

struct App {
    sessions: Vec<Session>,
    list_state: ListState,
    msg_scroll: u16,
}

impl App {
    fn new(sessions: Vec<Session>) -> Self {
        let mut list_state = ListState::default();
        if !sessions.is_empty() {
            list_state.select(Some(0));
        }
        App { sessions, list_state, msg_scroll: 0 }
    }

    fn selected(&self) -> Option<&Session> {
        self.list_state.selected().and_then(|i| self.sessions.get(i))
    }

    fn down(&mut self) {
        let n = self.sessions.len();
        if n == 0 { return; }
        let next = self.list_state.selected().map(|i| (i + 1).min(n - 1)).unwrap_or(0);
        self.list_state.select(Some(next));
        self.msg_scroll = 0;
    }

    fn up(&mut self) {
        let n = self.sessions.len();
        if n == 0 { return; }
        let prev = self.list_state.selected().map(|i| i.saturating_sub(1)).unwrap_or(0);
        self.list_state.select(Some(prev));
        self.msg_scroll = 0;
    }

    fn scroll_msgs_down(&mut self) { self.msg_scroll = self.msg_scroll.saturating_add(3); }
    fn scroll_msgs_up(&mut self)   { self.msg_scroll = self.msg_scroll.saturating_sub(3); }
}

// ─── Rendering ────────────────────────────────────────────────────────────────

fn render(app: &mut App, frame: &mut Frame) {
    let area = frame.area();

    // Clear entire frame to black
    frame.render_widget(Clear, area);
    frame.render_widget(Block::new().style(Style::new().bg(BG).fg(AMBER)), area);

    // Header strip
    let [header_area, body_area, footer_area] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);

    render_header(frame, header_area);

    // Body: left list + right detail
    let [list_area, detail_area] = Layout::horizontal([
        Constraint::Percentage(38),
        Constraint::Fill(1),
    ])
    .areas(body_area);

    render_session_list(app, frame, list_area);
    render_detail(app, frame, detail_area);
    render_footer(frame, footer_area);
}

fn amber_block(title: &str) -> Block<'static> {
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::new().fg(AMBER_DIM))
        .title(format!(" {title} "))
        .title_style(Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD))
        .style(Style::new().bg(BG))
}

fn render_header(frame: &mut Frame, area: Rect) {
    let title = Line::from(vec![
        Span::styled("◈ ", Style::new().fg(AMBER_DIM)),
        Span::styled("CLAUDE", Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD)),
        Span::styled(" SESSION BROWSER", Style::new().fg(AMBER)),
        Span::styled(" ◈", Style::new().fg(AMBER_DIM)),
    ]);

    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(Style::new().fg(AMBER_FAINT))
        .style(Style::new().bg(BG));

    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(title).centered().style(Style::new().bg(BG)),
        inner,
    );
}

fn render_session_list(app: &mut App, frame: &mut Frame, area: Rect) {
    let total = app.sessions.len();
    let block = amber_block(&format!("SESSIONS  {total}"));

    let items: Vec<ListItem> = app
        .sessions
        .iter()
        .map(|s| {
            let first_line = truncate(s.title(), 42);
            let ts = s.messages.last().map(|m| fmt_ts(&m.timestamp)).unwrap_or_default();
            let content = vec![
                Line::from(Span::styled(first_line, Style::new().fg(AMBER).bg(BG))),
                Line::from(Span::styled(
                    format!("  {ts}"),
                    Style::new().fg(TS_COLOR).bg(BG).add_modifier(Modifier::DIM),
                )),
            ];
            ListItem::new(content).style(Style::new().bg(BG))
        })
        .collect();

    let list = List::new(items)
        .block(block)
        .highlight_symbol("▶ ")
        .highlight_style(
            Style::new()
                .fg(AMBER_BRIGHT)
                .bg(SEL_BG)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_spacing(ratatui::widgets::HighlightSpacing::Always);

    frame.render_stateful_widget(list, area, &mut app.list_state);
}

fn render_detail(app: &App, frame: &mut Frame, area: Rect) {
    let session = match app.selected() {
        Some(s) => s,
        None => {
            frame.render_widget(amber_block("MESSAGES"), area);
            return;
        }
    };

    let short_uuid = &session.uuid[..8];
    let block = amber_block(&format!("MESSAGES  …{short_uuid}"));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line> = Vec::new();

    // Messages reversed (most recent first), all of them
    for msg in session.messages.iter().rev() {
        let ts = fmt_ts(&msg.timestamp);

        // Timestamp header
        lines.push(Line::from(vec![
            Span::styled("┄ ", Style::new().fg(AMBER_FAINT)),
            Span::styled(ts, Style::new().fg(TS_COLOR).add_modifier(Modifier::DIM)),
            Span::styled(" ┄", Style::new().fg(AMBER_FAINT)),
        ]));

        // Message body — split on newlines
        for text_line in msg.text.lines() {
            if text_line.is_empty() {
                lines.push(Line::default());
            } else {
                lines.push(Line::from(Span::styled(
                    text_line.to_owned(),
                    Style::new().fg(AMBER),
                )));
            }
        }

        lines.push(Line::default());
    }

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.msg_scroll, 0)),
        inner,
    );
}

fn render_footer(frame: &mut Frame, area: Rect) {
    let keys = Line::from(vec![
        Span::styled(" ↑↓ ", Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD)),
        Span::styled("navigate  ", Style::new().fg(AMBER_DIM)),
        Span::styled("j/k ", Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD)),
        Span::styled("scroll messages  ", Style::new().fg(AMBER_DIM)),
        Span::styled("enter ", Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD)),
        Span::styled("resume session  ", Style::new().fg(AMBER_DIM)),
        Span::styled("esc ", Style::new().fg(AMBER_BRIGHT).add_modifier(Modifier::BOLD)),
        Span::styled("quit", Style::new().fg(AMBER_DIM)),
    ]);
    frame.render_widget(
        Paragraph::new(keys)
            .style(Style::new().bg(BG).fg(AMBER_DIM))
            .centered(),
        area,
    );
}

// ─── Entry point ──────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let all = args.iter().any(|a| a == "--all" || a == "-a");

    let sessions = load_sessions(all).unwrap_or_else(|e| {
        eprintln!("{e}");
        std::process::exit(1);
    });

    if sessions.is_empty() {
        eprintln!("No sessions found.");
        std::process::exit(0);
    }

    let mut app = App::new(sessions);

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;

    let launch_uuid = loop {
        terminal.draw(|frame| render(&mut app, frame))?;

        if let Event::Key(key) = event::read()? {
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => break None,
                KeyCode::Down | KeyCode::Char('s') => app.down(),
                KeyCode::Up | KeyCode::Char('w') => app.up(),
                KeyCode::Char('j') => app.scroll_msgs_down(),
                KeyCode::Char('k') => app.scroll_msgs_up(),
                KeyCode::Enter => {
                    let uuid = app.selected().map(|s| s.uuid.clone());
                    break uuid;
                }
                _ => {}
            }
        }
    };

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    if let Some(uuid) = launch_uuid {
        use std::process::Command;
        let status = Command::new("claude")
            .args(["--dangerously-skip-permissions", "--resume", &uuid])
            .status();
        if let Err(e) = status {
            eprintln!("Failed to launch claude: {e}");
            std::process::exit(1);
        }
    }

    Ok(())
}

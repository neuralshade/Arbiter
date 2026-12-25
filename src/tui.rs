//! Optional Ratatui TUI front-end for Arbiter.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use ratatui::Terminal;

use crate::graph::ExecutionGraph;
use crate::observer::WriteObserver;
use crate::scheduler::{
    JobResult, JobStatus, OutputCallback, PostJobHook, PreJobHook, Scheduler, StatusCallback,
};

pub async fn run_tui(
    graph: &ExecutionGraph,
    scheduler: Arc<Scheduler>,
    observer: Arc<Mutex<WriteObserver>>,
) -> Result<HashMap<String, JobResult>, String> {
    let logs_buf: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let job_rows: Arc<Mutex<HashMap<String, (String, String)>>> = Arc::new(Mutex::new(
        graph
            .nodes
            .iter()
            .map(|n| (n.id.clone(), ("pending".to_string(), "-".to_string())))
            .collect(),
    ));

    let logs_cb = logs_buf.clone();
    let on_output: OutputCallback = Arc::new(move |jid: &str, line: &str| {
        let mut buf = logs_cb.lock().unwrap();
        buf.push(format!("[{jid}] {line}"));
        if buf.len() > 2000 {
            let drain = buf.len() - 2000;
            buf.drain(..drain);
        }
    });

    let rows_cb = job_rows.clone();
    let on_status: StatusCallback = Arc::new(move |st: &JobStatus| {
        let mut map = rows_cb.lock().unwrap();
        let exit_str = st
            .exit_code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".to_string());
        map.insert(st.job_id.clone(), (st.state.clone(), exit_str));
    });

    let obs_pre = observer.clone();
    let pre_hook: PreJobHook = Arc::new(move |node| {
        obs_pre.lock().unwrap().before_job(node);
    });

    let obs_post = observer.clone();
    let post_hook: PostJobHook = Arc::new(move |node, _res| {
        obs_post.lock().unwrap().after_job(node);
    });

    let graph_cloned = graph.clone();
    let sched_run = scheduler.clone();
    let run_handle = tokio::spawn(async move {
        sched_run
            .run(
                &graph_cloned,
                Some(on_output),
                Some(on_status),
                Some(pre_hook),
                Some(post_hook),
            )
            .await
    });

    enable_raw_mode().map_err(|e| format!("TUI raw mode error: {e}"))?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).map_err(|e| format!("TUI enter screen error: {e}"))?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).map_err(|e| format!("TUI init error: {e}"))?;

    let mut user_quit = false;
    loop {
        terminal
            .draw(|f| {
                let chunks = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Percentage(45),
                        Constraint::Percentage(50),
                        Constraint::Length(1),
                    ])
                    .split(f.area());

                let rows_map = job_rows.lock().unwrap();
                let rows: Vec<Row> = graph
                    .nodes
                    .iter()
                    .map(|n| {
                        let (state, exit) = rows_map
                            .get(&n.id)
                            .cloned()
                            .unwrap_or_else(|| ("pending".to_string(), "-".to_string()));
                        let state_style = match state.as_str() {
                            "done" => Style::default().fg(Color::Green),
                            "failed" | "cancelled" => Style::default().fg(Color::Red),
                            "running" => Style::default().fg(Color::Cyan),
                            "waiting" => Style::default().fg(Color::Yellow),
                            _ => Style::default(),
                        };
                        Row::new(vec![
                            Cell::from(n.id.clone()),
                            Cell::from(n.raw.clone()),
                            Cell::from(state).style(state_style),
                            Cell::from(n.display_resources.join(", ")),
                            Cell::from(exit),
                        ])
                    })
                    .collect();

                let table = Table::new(
                    rows,
                    [
                        Constraint::Length(6),
                        Constraint::Percentage(40),
                        Constraint::Length(12),
                        Constraint::Percentage(30),
                        Constraint::Length(8),
                    ],
                )
                .header(
                    Row::new(vec!["ID", "Command", "State", "Resources", "Exit"])
                        .style(Style::default().add_modifier(Modifier::BOLD)),
                )
                .block(Block::default().title("Arbiter Jobs").borders(Borders::ALL));
                f.render_widget(table, chunks[0]);

                let log_lines = logs_buf.lock().unwrap();
                let height = chunks[1].height.saturating_sub(2) as usize;
                let start = log_lines.len().saturating_sub(height);
                let visible = log_lines[start..].join("\n");
                let log_widget = Paragraph::new(visible)
                    .block(Block::default().title("Output").borders(Borders::ALL));
                f.render_widget(log_widget, chunks[1]);

                let footer = Paragraph::new(" [q] Quit / Cancel all jobs")
                    .style(Style::default().fg(Color::DarkGray));
                f.render_widget(footer, chunks[2]);
            })
            .map_err(|e| format!("TUI draw error: {e}"))?;

        if run_handle.is_finished() && user_quit {
            break;
        }

        if event::poll(Duration::from_millis(80)).unwrap_or(false) {
            if let Ok(Event::Key(key)) = event::read() {
                if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                    scheduler.cancel_all();
                    user_quit = true;
                    if run_handle.is_finished() {
                        break;
                    }
                }
            }
        }
    }

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    run_handle
        .await
        .map_err(|e| format!("Task join error: {e}"))?
}

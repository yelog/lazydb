use crate::security::sanitize_terminal_text;
use chrono::{DateTime, Local};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    widgets::{Block, Borders, Paragraph, Wrap},
};

pub fn render(frame: &mut Frame<'_>, area: Rect, tab: &crate::model::dashboard::MongoDashboardTab) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(3),
        ])
        .split(area);
    let operations_unavailable = tab.snapshot.as_ref().is_some_and(|snapshot| {
        snapshot
            .errors
            .iter()
            .any(|e| matches!(e.command, "currentOp" | "connection"))
    });
    let sample = match &tab.snapshot {
        Some(snapshot) => {
            let time = DateTime::<Local>::from(snapshot.sampled_at)
                .format("%H:%M:%S")
                .to_string();
            let status = if tab.monitor_error.is_some() {
                "Refresh failed · last"
            } else if operations_unavailable
                && snapshot.server_status.is_none()
                && snapshot.database_stats.is_none()
                && snapshot.collection_stats.is_none()
            {
                "Unavailable"
            } else if !snapshot.errors.is_empty() {
                "Partial"
            } else {
                "Sample"
            };
            format!("{status} {time}")
        }
        None if tab.monitor_error.is_some() => "Refresh failed · No sample".to_owned(),
        None => "No sample".to_owned(),
    };
    frame.render_widget(
        Paragraph::new(format!(
            "MongoDB monitor · {sample} · {}",
            sanitize_terminal_text(&tab.database)
        ))
        .block(Block::default().title("Overview").borders(Borders::ALL)),
        chunks[0],
    );
    let mut body = Vec::new();
    if let Some(error) = &tab.monitor_error {
        body.push(sanitize_terminal_text(error));
    }
    if let Some(snapshot) = &tab.snapshot {
        body.push(format!(
            "serverStatus: {}",
            if snapshot.server_status.is_some() {
                "available"
            } else {
                "unavailable"
            }
        ));
        body.push(format!(
            "dbStats: {}",
            if snapshot.database_stats.is_some() {
                "available"
            } else {
                "unavailable"
            }
        ));
        if operations_unavailable {
            body.push("currentOp: unavailable".into());
        } else {
            body.push(format!(
                "currentOp rows: {}",
                snapshot.current_operations.len()
            ));
        }
        for error in &snapshot.errors {
            body.push(format!(
                "{}: {}",
                error.command,
                sanitize_terminal_text(&error.message)
            ));
        }
    }
    for error in &tab.errors {
        let error = sanitize_terminal_text(error);
        if !body.contains(&error) {
            body.push(error);
        }
    }
    body.extend(tab.users.iter().map(|user| {
        format!(
            "user {}@{} · {} roles",
            user.name,
            user.database,
            user.roles.len()
        )
    }));
    body.extend(tab.roles.iter().map(|role| {
        format!(
            "role {}@{} · {} privileges",
            role.get_str("role").unwrap_or("unknown"),
            role.get_str("db").unwrap_or("unknown"),
            role.get_array("privileges").map_or(0, Vec::len)
        )
    }));
    if tab.loading {
        body.push("Sampling…".into());
    }
    frame.render_widget(
        Paragraph::new(body.join("\n"))
            .block(
                Block::default()
                    .title("Mongo metrics and permission details")
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        chunks[1],
    );
    frame.render_widget(
        Paragraph::new("r refresh · u users/roles · n new user · N new role")
            .block(Block::default().borders(Borders::ALL)),
        chunks[2],
    );
}

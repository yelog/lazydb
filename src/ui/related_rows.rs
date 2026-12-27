use super::*;
use crate::model::related_rows::Picker;

pub(super) fn render(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &App,
    picker: &Picker,
    theme: Theme,
    state: &mut UiState,
) {
    let count = picker.len_with_more();
    let visible = count
        .clamp(1, 12)
        .min(area.height.saturating_sub(5) as usize);
    let popup = centered(
        area,
        112.min(area.width),
        (visible as u16 + 5).min(area.height),
    );
    frame.render_widget(Clear, popup);
    let block = panel_block(" RELATED ROWS ", true, theme);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.is_empty() {
        return;
    }
    let incoming = app.profiles.iter().any(|p| {
        p.id == picker.source.connection.profile_id
            && crate::db::relationships::supports_incoming(p.kind)
    });
    let status = if picker.pending.is_some() {
        "Loading…"
    } else if picker.error.is_some() {
        "Read failed"
    } else if picker.next.is_some() {
        "Partial results"
    } else if picker.choices.is_empty() {
        "No visible foreign keys"
    } else if picker.shown.is_empty() {
        "No matches"
    } else {
        "Visible keys"
    };
    let coverage = if incoming {
        "→ references · ← referenced by"
    } else {
        "→ references · incoming unsupported"
    };
    let mut lines = vec![Line::from(Span::styled(
        format!("{status} · {coverage}"),
        theme.title(false),
    ))];
    let start = picker
        .selected
        .saturating_add(1)
        .saturating_sub(visible)
        .min(count.saturating_sub(visible));
    let mut reason = None;
    for i in start..(start + visible).min(count) {
        let selected = picker.selected == i;
        let choice = picker.shown.get(i).and_then(|&j| picker.choices.get(j));
        let disabled = choice.and_then(|v| v.disabled.as_deref());
        let label = choice.map_or_else(|| "Continue searching…".into(), |v| v.label());
        let style = Style::new()
            .fg(if disabled.is_some() {
                theme.muted
            } else {
                theme.text
            })
            .bg(if selected {
                theme.selection
            } else {
                theme.surface_raised
            });
        if selected {
            reason = disabled;
        }
        state.hit_regions.push(HitRegion {
            area: Rect::new(inner.x, inner.y + lines.len() as u16, inner.width, 1),
            target: HitTarget::ForeignKeySelectorRow(i),
        });
        lines.push(Line::from(Span::styled(
            format!(
                "{}{}{}",
                if selected { "› " } else { "  " },
                if disabled.is_some() { "× " } else { "" },
                sanitize_terminal_text(&label)
            ),
            style,
        )));
    }
    let search = format!(
        "/{}{}",
        picker.query,
        if picker.searching { "▏" } else { "" }
    );
    let detail = picker.error.as_deref().or(reason).unwrap_or(&search);
    lines.push(Line::from(Span::styled(
        sanitize_terminal_text(detail),
        Style::new().fg(theme.warning),
    )));
    lines.push(Line::from(Span::styled(
        "j/k move · / search loaded · Enter select · Esc cancel",
        Style::new().fg(theme.muted),
    )));
    state.hit_regions.push(HitRegion {
        area: Rect::new(inner.x, inner.y + lines.len() as u16 - 1, inner.width, 1),
        target: HitTarget::ForeignKeySelectorCancel,
    });
    frame.render_widget(
        Paragraph::new(lines).style(Style::new().bg(theme.surface_raised)),
        inner,
    );
}

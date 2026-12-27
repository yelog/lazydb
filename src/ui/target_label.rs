//! Compact target names for places where the database suffix matters.
use ratatui::{buffer::CellWidth, style::Style, text::Span};
use unicode_width::UnicodeWidthStr;

use crate::{
    model::execution_target::ExecutionTarget,
    profile::{ConnectionProfile, DatabaseKind},
    security::sanitize_terminal_text,
};

pub(super) fn single_line(text: &str) -> String {
    // Ratatui skips newline and tab glyphs in a single-line span. Remove
    // them before measuring so labels and their hit regions agree.
    sanitize_terminal_text(text).replace(['\n', '\t'], "")
}

/// Keep both ends of a long name, without splitting a wide or combined glyph.
pub(super) fn middle(text: &str, width: u16) -> String {
    let width = usize::from(width);
    let mut remaining = text.width();
    if remaining <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width - 1;
    let mut head = String::new();
    let mut head_width = 0;
    let mut tail = String::new();
    let mut in_head = true;
    for part in Span::raw(text).styled_graphemes(Style::default()) {
        let cells = part.symbol.width();
        if in_head && head_width + cells <= budget / 2 {
            head.push_str(part.symbol);
            head_width += cells;
        } else {
            in_head = false;
            if remaining <= budget - head_width {
                tail.push_str(part.symbol);
            }
        }
        remaining = remaining.saturating_sub(cells);
    }
    format!("{head}…{tail}")
}

pub(super) fn connection(
    profile: &ConnectionProfile,
    profiles: &[ConnectionProfile],
    width: u16,
) -> String {
    connection_with_id_budget(profile, profiles, width, width)
}

fn connection_with_id_budget(
    profile: &ConnectionProfile,
    profiles: &[ConnectionProfile],
    width: u16,
    id_budget: u16,
) -> String {
    let name = single_line(&profile.name);
    let label = middle(&name, width);
    let shortened = label.contains('…');
    let ambiguous = profiles.iter().any(|other| {
        other.id != profile.id
            && (other.name == profile.name
                || other.name == label
                || (shortened || other.name.chars().any(char::is_control))
                    && middle(&single_line(&other.name), width) == label)
    });
    if !ambiguous {
        return label;
    }
    let id = ExecutionTarget::from_profile(profile).connection_label(profiles);
    let id = format!("#{id}");
    let available = width.saturating_sub(id.cell_width() + 1);
    if available < 2 {
        return middle(&id, id_budget);
    }
    format!("{id} {}", middle(&name, available))
}

pub(super) fn location(kind: Option<DatabaseKind>, database: &str, schema: Option<&str>) -> String {
    let alias = matches!(
        kind,
        Some(
            DatabaseKind::MySql
                | DatabaseKind::MariaDb
                | DatabaseKind::TiDb
                | DatabaseKind::ClickHouse
                | DatabaseKind::Elasticsearch
                | DatabaseKind::OpenSearch
        )
    );
    match schema.filter(|schema| !schema.is_empty() && (!alias || *schema != database)) {
        Some(schema) if database.is_empty() => single_line(schema),
        Some(schema) => format!("{}.{}", single_line(database), single_line(schema)),
        None => single_line(database),
    }
}

/// Share the available width between the profile and its namespace. Give a
/// short side's unused cells to the other, keeping the separator outside.
pub(super) fn parts(
    profile: &ConnectionProfile,
    profiles: &[ConnectionProfile],
    location: &str,
    width: u16,
) -> (String, String) {
    let name_width = width.saturating_sub(location.cell_width().min(width / 2));
    let name = connection_with_id_budget(
        profile,
        profiles,
        name_width,
        width.saturating_sub(3).max(name_width),
    );
    let location = middle(location, width.saturating_sub(name.cell_width()));
    (name, location)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middle_preserves_combined_glyphs_and_fits_the_budget() {
        assert_eq!(middle("a\u{301}bcdef", 3), "a\u{301}…f");
        assert_eq!(middle("订单归档华北", 5), "订…北");
        for width in 0..15 {
            assert!(middle("订单👩‍💻归档华北", width).cell_width() <= width);
        }
    }

    #[test]
    fn a_schema_alias_does_not_repeat_the_database() {
        assert_eq!(
            location(Some(DatabaseKind::MySql), "app", Some("app")),
            "app"
        );
        assert_eq!(
            location(Some(DatabaseKind::Postgres), "app", Some("app")),
            "app.app"
        );
        assert_eq!(location(None, "app", Some("public")), "app.public");
        assert_eq!(location(None, "db\n1", Some("t\test")), "db1.test");
    }
}

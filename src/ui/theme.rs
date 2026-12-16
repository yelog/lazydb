use ratatui::style::{Color, Modifier, Style};

use crate::sql::HighlightKind;

pub(crate) mod external;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SyntaxColor {
    Keyword,
    Identifier,
    Relation,
    RelationAlias,
    Column,
    Type,
    Function,
    String,
    Number,
    Comment,
    Operator,
    Punctuation,
    Parameter,
    Plain,
}

pub(crate) const fn syntax_color_for_highlight(kind: HighlightKind) -> SyntaxColor {
    match kind {
        HighlightKind::Keyword => SyntaxColor::Keyword,
        HighlightKind::Identifier => SyntaxColor::Identifier,
        HighlightKind::Relation => SyntaxColor::Relation,
        HighlightKind::RelationAlias => SyntaxColor::RelationAlias,
        HighlightKind::Column => SyntaxColor::Column,
        HighlightKind::Type => SyntaxColor::Type,
        HighlightKind::Function => SyntaxColor::Function,
        HighlightKind::String => SyntaxColor::String,
        HighlightKind::Number => SyntaxColor::Number,
        HighlightKind::Comment => SyntaxColor::Comment,
        HighlightKind::Operator => SyntaxColor::Operator,
        HighlightKind::Punctuation => SyntaxColor::Punctuation,
        HighlightKind::Parameter => SyntaxColor::Parameter,
        HighlightKind::Plain => SyntaxColor::Plain,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Theme {
    pub background: Color,
    pub surface: Color,
    pub surface_raised: Color,
    pub border: Color,
    pub grid_header: Color,
    pub grid_header_text: Color,
    pub grid_border: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub action: Color,
    pub syntax_keyword: Color,
    pub syntax_identifier: Color,
    pub syntax_relation: Color,
    pub syntax_relation_alias: Color,
    pub syntax_column: Color,
    pub syntax_function: Color,
    pub syntax_number: Color,
    pub syntax_parameter: Color,
    pub syntax_type: Color,
    pub syntax_string: Color,
    pub syntax_comment: Color,
    pub syntax_operator: Color,
    pub syntax_punctuation: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub selection: Color,
    pub mouse_selection: Color,
    pub row_updated: Color,
    pub row_deleted: Color,
    pub row_deleted_background: Color,
    /// Background used to identify rows inserted during relation editing.
    pub row_inserted: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::deep_space()
    }
}

fn luminance(color: Color) -> Option<f64> {
    let Color::Rgb(r, g, b) = color else {
        return None;
    };
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    Some(0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b))
}

impl Theme {
    pub const fn for_color_mode(mode: crate::cli::ColorMode) -> Self {
        match mode {
            crate::cli::ColorMode::Auto | crate::cli::ColorMode::Always => Self::deep_space(),
            crate::cli::ColorMode::Never => Self::plain(),
        }
    }

    const fn plain() -> Self {
        Self {
            background: Color::Reset,
            surface: Color::Reset,
            surface_raised: Color::Reset,
            border: Color::Reset,
            grid_header: Color::Reset,
            grid_header_text: Color::Reset,
            grid_border: Color::Reset,
            text: Color::Reset,
            muted: Color::Reset,
            accent: Color::Reset,
            action: Color::Reset,
            syntax_keyword: Color::Reset,
            syntax_identifier: Color::Reset,
            syntax_relation: Color::Reset,
            syntax_relation_alias: Color::Reset,
            syntax_column: Color::Reset,
            syntax_function: Color::Reset,
            syntax_number: Color::Reset,
            syntax_parameter: Color::Reset,
            syntax_type: Color::Reset,
            syntax_string: Color::Reset,
            syntax_comment: Color::Reset,
            syntax_operator: Color::Reset,
            syntax_punctuation: Color::Reset,
            success: Color::Reset,
            warning: Color::Reset,
            error: Color::Reset,
            selection: Color::Reset,
            mouse_selection: Color::Reset,
            row_updated: Color::Reset,
            row_deleted: Color::Reset,
            row_deleted_background: Color::Reset,
            row_inserted: Color::Reset,
        }
    }

    pub const fn deep_space() -> Self {
        Self {
            background: Color::Rgb(7, 11, 18),
            surface: Color::Rgb(12, 19, 30),
            surface_raised: Color::Rgb(17, 28, 43),
            border: Color::Rgb(43, 66, 86),
            grid_header: Color::Rgb(15, 34, 44),
            grid_header_text: Color::Rgb(184, 235, 229),
            grid_border: Color::Rgb(58, 72, 84),
            text: Color::Rgb(215, 226, 237),
            muted: Color::Rgb(105, 126, 146),
            accent: Color::Rgb(99, 230, 216),
            action: Color::Rgb(101, 167, 255),
            syntax_keyword: Color::Rgb(99, 230, 216),
            syntax_identifier: Color::Rgb(215, 226, 237),
            syntax_relation: Color::Rgb(101, 167, 255),
            syntax_relation_alias: Color::Rgb(215, 226, 237),
            syntax_column: Color::Rgb(199, 146, 234),
            syntax_function: Color::Rgb(130, 170, 255),
            syntax_number: Color::Rgb(101, 167, 255),
            syntax_parameter: Color::Rgb(101, 167, 255),
            syntax_type: Color::Rgb(99, 230, 216),
            syntax_string: Color::Rgb(92, 200, 150),
            syntax_comment: Color::Rgb(105, 126, 146),
            syntax_operator: Color::Rgb(215, 226, 237),
            syntax_punctuation: Color::Rgb(215, 226, 237),
            success: Color::Rgb(92, 200, 150),
            warning: Color::Rgb(244, 184, 96),
            error: Color::Rgb(255, 107, 122),
            selection: Color::Rgb(26, 55, 70),
            mouse_selection: Color::Rgb(91, 69, 35),
            row_updated: Color::Rgb(36, 78, 102),
            row_deleted: Color::Rgb(255, 107, 122),
            row_deleted_background: Color::Rgb(44, 49, 56),
            row_inserted: Color::Rgb(24, 64, 46),
        }
    }

    pub fn base(self) -> Style {
        Style::new().fg(self.text).bg(self.background)
    }

    /// Reset as a foreground selects the terminal's text color, even when the
    /// theme uses Reset for transparency. Prefer a readable solid palette color.
    pub(super) fn on_fill(self, fill: Color) -> Color {
        let Some(bg) = luminance(fill) else {
            return self.background;
        };
        let contrast = |fg: f64| (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05);
        for color in [
            self.background,
            self.surface,
            self.surface_raised,
            self.text,
        ] {
            if luminance(color).is_some_and(|fg| contrast(fg) >= 4.5) {
                return color;
            }
        }
        if contrast(0.0) >= contrast(1.0) {
            Color::Rgb(0, 0, 0)
        } else {
            Color::Rgb(255, 255, 255)
        }
    }

    pub(super) fn on_accent(self) -> Color {
        self.on_fill(self.accent)
    }

    /// Plain mode uses reverse video because it has no palette colors.
    pub fn grid_active_cell(self) -> Style {
        if self.accent == Color::Reset {
            Style::new()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD)
                .remove_modifier(Modifier::DIM)
        } else {
            Style::new()
                .fg(self.on_accent())
                .bg(self.accent)
                .add_modifier(Modifier::BOLD)
                .remove_modifier(Modifier::DIM | Modifier::REVERSED)
        }
    }

    pub fn title(self, focused: bool) -> Style {
        Style::new()
            .fg(if focused { self.accent } else { self.muted })
            .bg(self.surface)
            .add_modifier(Modifier::BOLD)
    }

    pub fn dialog_button(self, tone: crate::ui::dialog::DialogTone) -> Style {
        Style::new()
            .fg(match tone {
                crate::ui::dialog::DialogTone::Normal => self.text,
                crate::ui::dialog::DialogTone::Danger => self.error,
            })
            .bg(self.surface)
    }

    pub fn dialog_primary_button(self, tone: crate::ui::dialog::DialogTone) -> Style {
        Style::new()
            .fg(match tone {
                crate::ui::dialog::DialogTone::Normal => self.accent,
                crate::ui::dialog::DialogTone::Danger => self.error,
            })
            .bg(self.surface)
            .add_modifier(Modifier::BOLD)
    }

    pub fn dialog_focused_button(self, tone: crate::ui::dialog::DialogTone) -> Style {
        let fill = match tone {
            crate::ui::dialog::DialogTone::Normal => self.accent,
            crate::ui::dialog::DialogTone::Danger => self.error,
        };
        Style::new()
            .fg(self.on_fill(fill))
            .bg(fill)
            .add_modifier(Modifier::BOLD)
    }

    pub fn dialog_disabled_button(self) -> Style {
        Style::new().fg(self.muted).bg(self.surface)
    }

    pub fn dialog_help_key(self) -> Style {
        Style::new()
            .fg(self.text)
            .bg(self.surface)
            .add_modifier(Modifier::BOLD)
    }

    pub fn dialog_help_description(self) -> Style {
        Style::new().fg(self.muted).bg(self.surface)
    }

    pub(crate) const fn syntax_color(self, kind: SyntaxColor) -> Color {
        match kind {
            SyntaxColor::Keyword => self.syntax_keyword,
            SyntaxColor::Identifier => self.syntax_identifier,
            SyntaxColor::Number => self.syntax_number,
            SyntaxColor::Parameter => self.syntax_parameter,
            SyntaxColor::Relation => self.syntax_relation,
            SyntaxColor::RelationAlias => self.syntax_relation_alias,
            SyntaxColor::Column => self.syntax_column,
            SyntaxColor::Type => self.syntax_type,
            SyntaxColor::Function => self.syntax_function,
            SyntaxColor::String => self.syntax_string,
            SyntaxColor::Comment => self.syntax_comment,
            SyntaxColor::Operator => self.syntax_operator,
            SyntaxColor::Punctuation => self.syntax_punctuation,
            SyntaxColor::Plain => self.text,
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::{Color, Modifier};

    use super::{SyntaxColor, Theme, syntax_color_for_highlight};
    use crate::sql::HighlightKind;

    #[test]
    fn transparent_highlights_use_legible_palette_colors_for_each_fill() {
        let mut theme = Theme::deep_space();
        theme.background = Color::Reset;
        theme.surface = Color::Reset;
        theme.error = Color::Rgb(110, 12, 40);
        assert_eq!(theme.grid_active_cell().fg, Some(theme.surface_raised));
        let danger = theme.dialog_focused_button(crate::ui::dialog::DialogTone::Danger);
        assert_eq!(danger.bg, Some(theme.error));
        assert_eq!(danger.fg, Some(theme.text));

        theme.surface_raised = Color::Rgb(249, 250, 252);
        theme.accent = Color::Rgb(10, 35, 110);
        assert_eq!(theme.on_accent(), theme.surface_raised);
    }

    #[test]
    fn unreadable_palette_falls_back_to_solid_black_or_white() {
        for (fill, expected) in [
            (Color::Rgb(160, 180, 170), Color::Rgb(0, 0, 0)),
            (Color::Rgb(50, 20, 40), Color::Rgb(255, 255, 255)),
        ] {
            let theme = Theme {
                background: fill,
                surface: fill,
                surface_raised: fill,
                text: fill,
                accent: fill,
                ..Theme::default()
            };
            assert_eq!(theme.on_accent(), expected);
        }
    }

    #[test]
    fn plain_focus_preserves_the_terminal_colors_and_reverses_the_cell() {
        let theme = Theme::plain();
        assert_eq!(theme.on_accent(), Color::Reset);
        assert!(
            theme
                .grid_active_cell()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }

    #[test]
    fn sql_highlight_kinds_use_the_editor_syntax_palette() {
        let mappings = [
            (HighlightKind::Keyword, SyntaxColor::Keyword),
            (HighlightKind::Identifier, SyntaxColor::Identifier),
            (HighlightKind::Relation, SyntaxColor::Relation),
            (HighlightKind::RelationAlias, SyntaxColor::RelationAlias),
            (HighlightKind::Column, SyntaxColor::Column),
            (HighlightKind::Type, SyntaxColor::Type),
            (HighlightKind::Function, SyntaxColor::Function),
            (HighlightKind::String, SyntaxColor::String),
            (HighlightKind::Number, SyntaxColor::Number),
            (HighlightKind::Comment, SyntaxColor::Comment),
            (HighlightKind::Operator, SyntaxColor::Operator),
            (HighlightKind::Punctuation, SyntaxColor::Punctuation),
            (HighlightKind::Parameter, SyntaxColor::Parameter),
            (HighlightKind::Plain, SyntaxColor::Plain),
        ];
        for (kind, expected) in mappings {
            assert_eq!(syntax_color_for_highlight(kind), expected);
        }
    }

    #[test]
    fn sql_highlight_kinds_respect_the_plain_color_mode() {
        let theme = Theme::for_color_mode(crate::cli::ColorMode::Never);
        for kind in [
            HighlightKind::Keyword,
            HighlightKind::Column,
            HighlightKind::String,
            HighlightKind::Number,
        ] {
            assert_eq!(
                theme.syntax_color(syntax_color_for_highlight(kind)),
                Color::Reset
            );
        }
    }

    #[test]
    fn syntax_categories_match_the_editor_palette() {
        let theme = Theme::deep_space();

        assert_eq!(
            theme.syntax_color(SyntaxColor::Keyword),
            theme.syntax_keyword
        );
        assert_eq!(
            theme.syntax_color(SyntaxColor::Identifier),
            theme.syntax_identifier
        );
        assert_eq!(theme.syntax_color(SyntaxColor::Type), theme.syntax_type);
        assert_eq!(theme.syntax_color(SyntaxColor::String), theme.syntax_string);
        assert_eq!(
            theme.syntax_color(SyntaxColor::Comment),
            theme.syntax_comment
        );
        assert_eq!(theme.syntax_color(SyntaxColor::Plain), theme.text);
        assert_eq!(
            theme.syntax_color(SyntaxColor::Relation),
            theme.syntax_relation
        );
        assert_eq!(
            theme.syntax_color(SyntaxColor::RelationAlias),
            theme.syntax_relation_alias
        );
        assert_eq!(theme.syntax_color(SyntaxColor::Column), theme.syntax_column);
        assert_eq!(
            theme.syntax_color(SyntaxColor::Function),
            theme.syntax_function
        );
        assert_ne!(
            theme.syntax_color(SyntaxColor::Relation),
            theme.syntax_color(SyntaxColor::RelationAlias)
        );
        assert_ne!(
            theme.syntax_color(SyntaxColor::Relation),
            theme.syntax_color(SyntaxColor::Column)
        );
        assert_ne!(
            theme.syntax_color(SyntaxColor::RelationAlias),
            theme.syntax_color(SyntaxColor::Column)
        );
    }

    #[test]
    fn syntax_categories_can_differ_from_related_ui_colors() {
        let mut theme = Theme::deep_space();
        theme.syntax_keyword = Color::Rgb(1, 2, 3);
        theme.syntax_string = Color::Rgb(4, 5, 6);

        assert_ne!(theme.syntax_color(SyntaxColor::Keyword), theme.accent);
        assert_ne!(theme.syntax_color(SyntaxColor::String), theme.success);
    }

    #[test]
    fn plain_theme_resets_semantic_syntax_colors() {
        let theme = Theme::for_color_mode(crate::cli::ColorMode::Never);
        for kind in [
            SyntaxColor::Relation,
            SyntaxColor::RelationAlias,
            SyntaxColor::Column,
            SyntaxColor::Type,
            SyntaxColor::Function,
        ] {
            assert_eq!(theme.syntax_color(kind), Color::Reset);
        }
    }
}

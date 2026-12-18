use ratatui::style::{Color, Modifier, Style};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeKind {
    #[default]
    Dark,
    Light,
    HighContrast,
}

impl ThemeKind {
    pub fn cycle(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::HighContrast,
            Self::HighContrast => Self::Dark,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "high-contrast" | "high_contrast" | "hc" => Some(Self::HighContrast),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::HighContrast => "high-contrast",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TuiTheme {
    pub kind: ThemeKind,
    pub border: Style,
    pub border_focused: Style,
    pub title: Style,
    pub user_label: Style,
    pub assistant_label: Style,
    pub system_text: Style,
    pub heading: Style,
    pub bold: Style,
    pub inline_code: Style,
    pub code_block: Style,
    pub code_fence_label: Style,
    pub quote: Style,
    pub diff_add: Style,
    pub diff_del: Style,
    pub diff_hunk: Style,
    pub diff_header: Style,
    pub status_bar: Style,
    pub ok: Style,
    pub warn: Style,
    pub danger: Style,
    pub muted: Style,
    pub highlight: Style,
    pub modal_border: Style,
}

impl Default for TuiTheme {
    fn default() -> Self {
        Self::dark()
    }
}

impl TuiTheme {
    pub fn from_kind(kind: ThemeKind) -> Self {
        match kind {
            ThemeKind::Dark => Self::dark(),
            ThemeKind::Light => Self::light(),
            ThemeKind::HighContrast => Self::high_contrast(),
        }
    }

    pub fn dark() -> Self {
        Self {
            kind: ThemeKind::Dark,
            border: Style::default().fg(Color::DarkGray),
            border_focused: Style::default().fg(Color::Cyan),
            title: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            user_label: Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
            assistant_label: Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            system_text: Style::default().fg(Color::Yellow),
            heading: Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
            bold: Style::default().add_modifier(Modifier::BOLD),
            inline_code: Style::default().fg(Color::Yellow),
            code_block: Style::default().fg(Color::LightYellow),
            code_fence_label: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            quote: Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::ITALIC),
            diff_add: Style::default().fg(Color::Green),
            diff_del: Style::default().fg(Color::Red),
            diff_hunk: Style::default().fg(Color::Cyan),
            diff_header: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            status_bar: Style::default().bg(Color::DarkGray).fg(Color::White),
            ok: Style::default().fg(Color::Green),
            warn: Style::default().fg(Color::Yellow),
            danger: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::DarkGray),
            highlight: Style::default()
                .bg(Color::Blue)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
            modal_border: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        }
    }

    pub fn light() -> Self {
        Self {
            kind: ThemeKind::Light,
            border: Style::default().fg(Color::Gray),
            border_focused: Style::default().fg(Color::Blue),
            title: Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
            user_label: Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
            assistant_label: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
            system_text: Style::default().fg(Color::Magenta),
            heading: Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
            bold: Style::default().add_modifier(Modifier::BOLD),
            inline_code: Style::default().fg(Color::Magenta),
            code_block: Style::default().fg(Color::DarkGray),
            code_fence_label: Style::default().fg(Color::Gray),
            quote: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            diff_add: Style::default().fg(Color::Green),
            diff_del: Style::default().fg(Color::Red),
            diff_hunk: Style::default().fg(Color::Blue),
            diff_header: Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            status_bar: Style::default().bg(Color::Gray).fg(Color::Black),
            ok: Style::default().fg(Color::Green),
            warn: Style::default().fg(Color::Magenta),
            danger: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::Gray),
            highlight: Style::default()
                .bg(Color::Cyan)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
            modal_border: Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        }
    }

    pub fn high_contrast() -> Self {
        Self {
            kind: ThemeKind::HighContrast,
            border: Style::default().fg(Color::White),
            border_focused: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            title: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            user_label: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            assistant_label: Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
            system_text: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            heading: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            bold: Style::default().add_modifier(Modifier::BOLD),
            inline_code: Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
            code_block: Style::default().fg(Color::White),
            code_fence_label: Style::default().fg(Color::Cyan),
            quote: Style::default().fg(Color::Cyan),
            diff_add: Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
            diff_del: Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
            diff_hunk: Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
            diff_header: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            status_bar: Style::default()
                .bg(Color::White)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
            ok: Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
            warn: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            danger: Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
            muted: Style::default().fg(Color::Gray),
            highlight: Style::default()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
            modal_border: Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        }
    }
}

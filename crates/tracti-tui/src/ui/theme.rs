//! Design tokens: the only place styles and glyphs are defined.
//!
//! Colors come from the terminal's own palette: named ANSI colors and
//! modifiers only, never RGB, so tracti follows whatever theme the terminal
//! uses (dark or light). Other clients map the same roles onto their own
//! palette; see `docs/dev/ui.md`.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use tracti_model::Provider;

/// Data marks: bars, meters, live markers, the active tab.
pub const ACCENT: Color = Color::Cyan;
/// Ahead of pace, near an allocation, a peer that cannot be reached.
pub const WARN: Color = Color::Yellow;
/// Runs out before reset, over an allocation, errors.
pub const DANGER: Color = Color::Red;

/// A provider's series color: chart segments and the dot beside its name.
/// Used only next to a provider, so it never reads as a warning.
pub fn provider_color(p: Provider) -> Color {
    match p {
        // Light red renders orange-ish in most themes.
        Provider::Claude => Color::LightRed,
        Provider::Codex => Color::White,
        Provider::Antigravity => Color::Magenta,
    }
}

pub fn provider(p: Provider) -> Style {
    Style::new().fg(provider_color(p))
}

/// `● ` in the provider's color.
pub fn provider_dot(p: Provider) -> Span<'static> {
    Span::styled(format!("{} ", glyph::LIVE), provider(p))
}

/// Body text: the terminal's default foreground.
pub fn text() -> Style {
    Style::new()
}
/// Secondary text: labels, units, times, column headers.
pub fn muted() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}
/// The figure a row is about (a cost, a percentage), names of accounts.
pub fn strong() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}
pub fn accent() -> Style {
    Style::new().fg(ACCENT)
}
pub fn warn() -> Style {
    Style::new().fg(WARN)
}
pub fn danger() -> Style {
    Style::new().fg(DANGER)
}
/// Section labels (`PLANS`, `PROJECTS`).
pub fn label() -> Style {
    Style::new().add_modifier(Modifier::DIM | Modifier::BOLD)
}
/// The selected table row, an active chip.
pub fn selected() -> Style {
    Style::new().add_modifier(Modifier::REVERSED)
}
/// The key letter of a chip (`p` in `provider`).
pub fn key_letter() -> Style {
    Style::new().add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
}

/// Tone of a mark: the accent, or a warning/danger color.
pub use tracti_view::plan::Tone;

/// A tone's style.
pub trait ToneStyle {
    fn style(self) -> Style;
}

impl ToneStyle for Tone {
    fn style(self) -> Style {
        match self {
            Tone::Normal => accent(),
            Tone::Warn => warn(),
            Tone::Danger => danger(),
            Tone::Faint => muted(),
        }
    }
}

/// Glyphs. Box-drawing and block elements only, present in every
/// monospace font the TUI targets.
pub mod glyph {
    pub const LIVE: &str = "●";
    pub const ALERT: &str = "▲";
    pub const RESET: &str = "↻";
    pub const SEP: &str = "·";
    /// Between the levels of a path (Explore's filters).
    pub const PATH: &str = "›";
    /// Before typed text.
    pub const PROMPT: &str = "›";
    pub const MORE: &str = "…";
    /// Meter: used (heavy), track (light).
    pub const METER_FILL: &str = "━";
    pub const METER_TRACK: &str = "─";
    /// An estimated share (misc).
    pub const LIGHT: &str = "░";
    /// Horizontal bars with eighth-cell precision.
    pub const H_EIGHTHS: [&str; 9] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉", "█"];
    /// Column chart, bottom-up eighths.
    pub const V_EIGHTHS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
}

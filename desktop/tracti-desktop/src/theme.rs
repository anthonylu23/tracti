//! docs/dev/ui.md's roles on the host's palette: the system appearance (light
//! or dark) and accent colour, Rune's neutral theme for the surfaces, and
//! fixed hues only for warn, danger and the providers.

use rune::tok::{self, TextStyle};
use rune::{Color, oklch, oklcha};
use tracti_model::Provider;
use tracti_view::plan::Tone;

#[derive(Debug, Clone, Copy)]
pub struct Paint {
    pub dark: bool,
    pub bg: Color,
    /// The sidebar and other quiet surfaces.
    pub sidebar: Color,
    pub text: Color,
    pub muted: Color,
    /// Section labels, and the faintest text (`0%`, idle windows).
    pub faint: Color,
    pub accent: Color,
    pub warn: Color,
    pub danger: Color,
    /// A meter's or bar's empty track.
    pub track: Color,
    /// Selected rows: the accent, lightly.
    pub selected: Color,
    pub hover: Color,
    /// Raised surfaces (plan cards, settings groups) and their edge.
    pub card: Color,
    pub card_border: Color,
    pub separator: Color,
    /// Segmented controls and switches.
    pub control_track: Color,
    pub control_off: Color,
    pub indicator: Color,
    pub knob: Color,
    pub shadow: Color,
}

impl Paint {
    pub fn new(dark: bool, accent: Color) -> Paint {
        let t = tok::theme(dark);
        Paint {
            dark,
            bg: t.bg,
            sidebar: if dark {
                oklch(0.165, 0.004, 265.0)
            } else {
                oklch(0.935, 0.004, 265.0)
            },
            text: t.text,
            muted: t.text_secondary,
            faint: if dark {
                oklch(0.55, 0.008, 265.0)
            } else {
                oklch(0.62, 0.01, 265.0)
            },
            accent,
            warn: if dark {
                oklch(0.82, 0.15, 85.0)
            } else {
                oklch(0.66, 0.15, 70.0)
            },
            danger: if dark {
                oklch(0.68, 0.19, 25.0)
            } else {
                oklch(0.58, 0.2, 27.0)
            },
            track: if dark {
                oklcha(1.0, 0.0, 0.0, 0.09)
            } else {
                oklcha(0.2, 0.01, 265.0, 0.1)
            },
            selected: accent.alpha(if dark { 0.22 } else { 0.16 }),
            hover: t.hover,
            card: t.card,
            card_border: t.card_border,
            separator: t.separator,
            control_track: t.control_track,
            control_off: t.control_off,
            indicator: t.indicator,
            knob: t.knob,
            shadow: t.shadow,
        }
    }

    pub fn tone(&self, t: Tone) -> Color {
        match t {
            Tone::Normal => self.accent,
            Tone::Warn => self.warn,
            Tone::Danger => self.danger,
            Tone::Faint => self.faint,
        }
    }

    /// A provider's series colour (legend dots, chart segments): claude's
    /// clay, codex a neutral, antigravity magenta. Never a warning hue.
    pub fn provider(&self, p: Provider) -> Color {
        match (p, self.dark) {
            (Provider::Claude, true) => oklch(0.72, 0.13, 40.0),
            (Provider::Claude, false) => oklch(0.62, 0.14, 40.0),
            (Provider::Codex, true) => oklch(0.86, 0.01, 265.0),
            (Provider::Codex, false) => oklch(0.42, 0.015, 265.0),
            (Provider::Antigravity, true) => oklch(0.7, 0.19, 330.0),
            (Provider::Antigravity, false) => oklch(0.58, 0.21, 330.0),
        }
    }
}

const TNUM: &str = "'tnum' 1";

/// Body text.
pub const BODY: TextStyle = TextStyle::new(13.0, 400.0);
/// Figures: tabular, so columns of numbers line up.
pub const NUM: TextStyle = TextStyle::new(13.0, 400.0).features(TNUM);
pub const NUM_STRONG: TextStyle = TextStyle::new(13.0, 600.0).features(TNUM);
pub const STRONG: TextStyle = TextStyle::new(13.0, 600.0);
pub const SMALL: TextStyle = TextStyle::new(11.5, 400.0);
/// Small figures (axis labels, ages).
pub const SMALL_NUM: TextStyle = TextStyle::new(11.5, 400.0).features(TNUM);
/// A control's label (`Group by`), a stat's caption.
pub const LABEL: TextStyle = TextStyle::new(12.0, 500.0);
/// A section's title (`Plans`).
pub const HEADING: TextStyle = TextStyle::new(14.0, 650.0);
/// An entity's name (a session) above its details; the window's title.
pub const TITLE: TextStyle = TextStyle::new(17.0, 650.0);
/// The brand next to the logo.
pub const BRAND: TextStyle = TextStyle::new(15.0, 700.0);
/// A headline figure (the overview's spend, tokens, sessions).
pub const STAT: TextStyle = TextStyle::new(24.0, 650.0).features(TNUM);

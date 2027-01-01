//! WinUI 3 UI modules and shared design tokens for Rekord Ripper Windows.

pub mod activity;
pub mod cover_review;
pub mod deck;
pub mod dialogs;
pub mod discovery;
pub mod inspector;
pub mod menu;
pub mod review_sheet;
pub mod settings;
pub mod sidebar;
pub mod table;

use windows_reactor::*;

// Shared dark-first Fluent palette matching macOS & Rekordbox 7 aesthetics.
pub const BG_APP: Color = Color::argb(255, 24, 26, 31);
pub const BG_SURFACE: Color = Color::argb(255, 31, 34, 41);
pub const BG_ELEVATED: Color = Color::argb(255, 40, 44, 53);
pub const BG_ROW_ALT: Color = Color::argb(14, 255, 255, 255);
pub const BG_SELECTION: Color = Color::argb(72, 60, 140, 255);
pub const BORDER_SUBTLE: Color = Color::argb(38, 255, 255, 255);
pub const TEXT_MUTED: Color = Color::argb(180, 220, 224, 232);
pub const ACCENT_BLUE: Color = Color::argb(255, 76, 154, 255);
pub const TONE_GOOD: Color = Color::argb(255, 92, 206, 122);
pub const TONE_WARN: Color = Color::argb(255, 245, 174, 66);
pub const TONE_BAD: Color = Color::argb(255, 235, 86, 82);
pub const TONE_PURPLE: Color = Color::argb(255, 178, 126, 255);

/// Exact Rekordbox 7 "Colorful" palette for Hot Cues A..H (djmdCue.Kind).
pub fn cue_color(kind: i64) -> Color {
    match kind {
        1 => Color::argb(255, 235, 75, 113),  // A #EB4B71
        2 => Color::argb(255, 98, 170, 215),  // B #62AAD7
        3 => Color::argb(255, 140, 191, 82),  // C #8CBF52
        5 => Color::argb(255, 162, 116, 247), // D #A274F7
        6 => Color::argb(255, 104, 207, 120), // E #68CF78
        7 => Color::argb(255, 209, 107, 50),  // F #D16B32
        8 => Color::argb(255, 58, 89, 246),   // G #3A59F6
        9 => Color::argb(255, 192, 176, 57),  // H #C0B039
        _ => Color::argb(255, 230, 56, 56),   // Memory Cue red
    }
}

pub fn pill(text: impl AsRef<str>, color: Color) -> View {
    Border::new()
        .height(18.0)
        .padding(Thickness::xy(6.0, 0.0))
        .vertical_alignment(VerticalAlignment::Center)
        .corner_radius(4.0)
        .background(Brush::Solid(Color::argb(38, color.r, color.g, color.b)))
        .border_brush(Brush::Solid(Color::argb(120, color.r, color.g, color.b)))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            TextBlock::new()
                .text(text.as_ref())
                .font_size(10.5)
                .max_lines(1)
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .text_alignment(TextAlignment::Center)
                .foreground(Brush::Solid(color)),
        )
        .into()
}

pub fn callout(text: impl AsRef<str>, tone: Color) -> View {
    Border::new()
        .padding(Thickness::uniform(10.0))
        .corner_radius(6.0)
        .background(Brush::Solid(Color::argb(32, tone.r, tone.g, tone.b)))
        .border_brush(Brush::Solid(Color::argb(110, tone.r, tone.g, tone.b)))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            TextBlock::new()
                .text(text.as_ref())
                .font_size(12.5)
                .text_wrapping(TextWrapping::Wrap)
                .is_text_selection_enabled(true)
                .foreground(Brush::Solid(tone)),
        )
        .into()
}

pub fn section_header(title: impl AsRef<str>) -> View {
    TextBlock::new()
        .text(title.as_ref())
        .font_size(12.0)
        .foreground(Brush::Solid(TEXT_MUTED))
        .into()
}

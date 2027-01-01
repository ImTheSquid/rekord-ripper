//! Confirmation & Review modal (`Transfer`, `ForceApply`, `ImportRows`,
//! `ClearQueue`, `Analyze`) — parity with `ReviewSheet.swift`.

use rekord_ripper::session::view::Tone;
use rekord_ripper::session::{ConfirmKind, StatusLevel};
use windows_reactor::*;

use crate::core_worker::ConfirmSnapshot;
use crate::messages::AppMessage;
use crate::state::AppState;
use crate::ui::inspector::build_cue_strip;
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD,
    TONE_WARN, callout, pill, section_header,
};

pub fn build_review_dialog(
    state: &AppState,
    confirm: &ConfirmSnapshot,
    sender: LocalSender<AppMessage>,
) -> ContentDialog {
    let mut body_items: Vec<View> = Vec::new();

    if confirm.kind == ConfirmKind::Transfer
        && let Some(first) = confirm.plans.first()
    {
        body_items.push(
            TextBlock::new()
                .text(format!(
                    "From \"{}\" — {}",
                    first.src_title, first.src_artist
                ))
                .foreground(Brush::Solid(TEXT_MUTED))
                .into(),
        );
    }

    if confirm.kind == ConfirmKind::ForceApply {
        let waiver: String = confirm
            .view
            .lines
            .iter()
            .take(2)
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !waiver.is_empty() {
            body_items.push(callout(waiver, TONE_BAD));
        }
    }

    match confirm.kind {
        ConfirmKind::Transfer | ConfirmKind::ForceApply => {
            for plan in &confirm.plans {
                let mut rows: Vec<View> = vec![
                    TextBlock::new()
                        .text(if plan.dst_title.is_empty() {
                            "(untitled)"
                        } else {
                            &plan.dst_title
                        })
                        .font_size(14.0)
                        .into(),
                    TextBlock::new()
                        .text(&plan.dst_artist)
                        .font_size(12.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .into(),
                ];
                for c in &plan.changes {
                    let changed = c.before != c.after;
                    rows.push(
                        Grid::new()
                            .columns([
                                GridLength::Pixel(96.0),
                                GridLength::Star(1.0),
                                GridLength::Pixel(22.0),
                                GridLength::Star(1.0),
                            ])
                            .children((
                                TextBlock::new()
                                    .text(&c.label)
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .grid_column(0),
                                TextBlock::new()
                                    .text(if c.before.is_empty() {
                                        "—"
                                    } else {
                                        &c.before
                                    })
                                    .font_size(12.0)
                                    .grid_column(1),
                                TextBlock::new()
                                    .text("→")
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(if changed {
                                        ACCENT_BLUE
                                    } else {
                                        TEXT_MUTED
                                    }))
                                    .grid_column(2),
                                TextBlock::new()
                                    .text(if c.after.is_empty() { "—" } else { &c.after })
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(if changed {
                                        TONE_GOOD
                                    } else {
                                        TEXT_MUTED
                                    }))
                                    .grid_column(3),
                            ))
                            .into(),
                    );
                }
                if let Some(len) = plan.length_ms {
                    rows.push(
                        Grid::new()
                            .columns([GridLength::Pixel(46.0), GridLength::Star(1.0)])
                            .column_spacing(6.0)
                            .children((
                                TextBlock::new()
                                    .text("Now")
                                    .font_size(11.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .grid_column(0),
                                Border::new()
                                    .grid_column(1)
                                    .content(build_cue_strip(&plan.cues_before, len)),
                            ))
                            .into(),
                    );
                    rows.push(
                        Grid::new()
                            .columns([GridLength::Pixel(46.0), GridLength::Star(1.0)])
                            .column_spacing(6.0)
                            .children((
                                TextBlock::new()
                                    .text("After")
                                    .font_size(11.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .grid_column(0),
                                Border::new()
                                    .grid_column(1)
                                    .content(build_cue_strip(&plan.cues_after, len)),
                            ))
                            .into(),
                    );
                }
                for w in &plan.warnings {
                    rows.push(callout(w, TONE_WARN));
                }
                body_items.push(review_card(rows));
            }
            if let Some(pos) = confirm.view.lines.iter().position(|(_, s)| s == "Skipped:") {
                body_items.push(section_header("Skipped"));
                for (_, s) in &confirm.view.lines[pos + 1..] {
                    body_items.push(
                        TextBlock::new()
                            .text(s.trim())
                            .font_size(12.0)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap)
                            .into(),
                    );
                }
            }
        }
        ConfirmKind::Analyze => {
            for r in &confirm.analyze_reviews {
                let p = &r.plan;
                let old = p
                    .old_bpm
                    .map(|b| format!("{b:.2}"))
                    .unwrap_or_else(|| "—".into());
                let regime = match p.grid.regime.as_str() {
                    "constant" => "Constant",
                    "piecewise" => "Piecewise",
                    "elastic" => "Elastic",
                    other => other,
                };
                let mut pills = vec![
                    pill(regime, ACCENT_BLUE),
                    pill(format!("{}/4", p.grid.dominant_meter), TEXT_MUTED),
                ];
                if r.will_lock {
                    pills.push(pill("Lock", TONE_WARN));
                }
                body_items.push(review_card(vec![
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .children((
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .grid_column(0)
                                .children((
                                    TextBlock::new()
                                        .text(if p.title.is_empty() {
                                            "(untitled)"
                                        } else {
                                            &p.title
                                        })
                                        .font_size(13.5),
                                    TextBlock::new()
                                        .text(&p.artist)
                                        .font_size(12.0)
                                        .foreground(Brush::Solid(TEXT_MUTED)),
                                )),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(4.0)
                                .grid_column(1)
                                .children(pills),
                        ))
                        .into(),
                    TextBlock::new()
                        .text(format!(
                            "BPM {old} → {:.2}   ·   {} beats   ·   {} anchor(s)   ·   {}",
                            p.grid.median_bpm,
                            p.grid.beats.len(),
                            p.grid.anchors_sec.len(),
                            if p.anlz_exists {
                                "Patch ANLZ"
                            } else {
                                "Create ANLZ"
                            }
                        ))
                        .font_size(12.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .into(),
                ]));
            }
            for (tone, text) in &confirm.view.lines {
                if matches!(tone, Tone::Warn | Tone::Bad | Tone::Muted) {
                    body_items.push(
                        TextBlock::new()
                            .text(text.as_str())
                            .font_size(12.0)
                            .foreground(Brush::Solid(tone_color(*tone)))
                            .text_wrapping(TextWrapping::Wrap)
                            .into(),
                    );
                }
            }
        }
        ConfirmKind::ImportRows | ConfirmKind::ClearQueue | ConfirmKind::Relocate => {
            for (tone, text) in &confirm.view.lines {
                body_items.push(
                    TextBlock::new()
                        .text(text.as_str())
                        .font_size(12.5)
                        .foreground(Brush::Solid(tone_color(*tone)))
                        .text_wrapping(TextWrapping::Wrap)
                        .is_text_selection_enabled(true)
                        .into(),
                );
            }
        }
    }

    if state.status_level == StatusLevel::Err && !state.status_text.is_empty() {
        body_items.push(callout(&state.status_text, TONE_BAD));
    }

    let kind = confirm.kind;
    let show_apply_only = kind == ConfirmKind::Analyze
        && (confirm.view.accept == "Apply & Lock"
            || confirm.analyze_reviews.iter().any(|r| r.will_lock));

    if show_apply_only {
        let s_later = sender.clone();
        body_items.push(
            Button::new()
                .content("Review Later (Keep in Activity)")
                .on_click(move || {
                    let _ = s_later.send(AppMessage::DismissConfirm);
                })
                .into(),
        );
    }

    let s_res = sender;
    ContentDialog::new()
        .is_open(true)
        .title(&confirm.view.title)
        .primary_button_text(&confirm.view.accept)
        .secondary_button_text(if show_apply_only {
            "Apply Only"
        } else {
            "Later"
        })
        .close_button_text("Cancel")
        .default_button(
            if matches!(kind, ConfirmKind::ClearQueue | ConfirmKind::ForceApply) {
                ContentDialogButton::Close
            } else {
                ContentDialogButton::Primary
            },
        )
        .content(
            ScrollViewer::new()
                .width(492.0)
                .max_height(460.0)
                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                .content(
                    Border::new()
                        .width(476.0)
                        .padding(Thickness::new(0.0, 0.0, 14.0, 0.0))
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .spacing(10.0)
                                .children(body_items),
                        ),
                ),
        )
        .on_closed(move |res: ContentDialogResult| match res {
            ContentDialogResult::Primary => {
                let _ = s_res.send(AppMessage::AcceptConfirm(kind));
            }
            ContentDialogResult::Secondary => {
                if show_apply_only {
                    let _ = s_res.send(AppMessage::AcceptAnalyzeWithoutLock);
                } else {
                    let _ = s_res.send(AppMessage::DismissConfirm);
                }
            }
            _ => {
                let _ = s_res.send(AppMessage::CancelConfirm(kind));
            }
        })
}

fn review_card(children: Vec<View>) -> View {
    Border::new()
        .padding(Thickness::uniform(10.0))
        .corner_radius(6.0)
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(children),
        )
        .into()
}

fn tone_color(tone: Tone) -> Color {
    match tone {
        Tone::Good => TONE_GOOD,
        Tone::Warn => TONE_WARN,
        Tone::Bad => TONE_BAD,
        Tone::Active => ACCENT_BLUE,
        Tone::Muted => TEXT_MUTED,
        Tone::Plain | Tone::Strong => Color::argb(255, 240, 242, 248),
    }
}

#[allow(dead_code)]
fn _keep_surface() {
    let _ = BG_SURFACE;
}

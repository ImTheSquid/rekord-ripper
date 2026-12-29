//! Interactive Cover Art Visual Review modal (Single-track candidate grid +
//! local/file picker, and Batch review with `Select Strong (≥80%)` / `Select All` / `Clear`).

use std::sync::Arc;

use rekord_ripper::session::covers::{CoverReviewPayload, STRONG_COVER_SCORE};
use windows_reactor::*;

use crate::artwork::ArtworkCache;
use crate::messages::AppMessage;
use crate::state::AppState;
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_SELECTION, BORDER_SUBTLE, TEXT_MUTED, TONE_GOOD, TONE_WARN, pill,
};

pub fn build_cover_review_dialog(
    state: &AppState,
    artwork: &Arc<ArtworkCache>,
    review: &CoverReviewPayload,
    sender: LocalSender<AppMessage>,
) -> ContentDialog {
    let mut items: Vec<View> = Vec::new();

    // Summary & batch quick-select controls
    let selected_count = state.cover_selections.len() + state.cover_custom_files.len();
    let s_strong = sender.clone();
    let s_all = sender.clone();
    let s_clr = sender.clone();

    items.push(
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .children((
                TextBlock::new()
                    .text(format!(
                        "{} track(s) · {} selected",
                        review.tracks.len(),
                        selected_count
                    ))
                    .font_size(12.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .vertical_alignment(VerticalAlignment::Center),
                Button::new()
                    .content(format!("Select Strong (≥{STRONG_COVER_SCORE}%)"))
                    .on_click(move || {
                        let _ = s_strong.send(AppMessage::CoverSelectStrong);
                    }),
                Button::new().content("Select All").on_click(move || {
                    let _ = s_all.send(AppMessage::CoverSelectAll);
                }),
                Button::new().content("Clear").on_click(move || {
                    let _ = s_clr.send(AppMessage::CoverClearAll);
                }),
            ))
            .into(),
    );

    if review.skipped_absent > 0 || review.skipped_has_cover > 0 || review.truncated > 0 {
        items.push(
            TextBlock::new()
                .text(format!(
                    "Skipped: {} missing, {} already have cover, {} truncated",
                    review.skipped_absent, review.skipped_has_cover, review.truncated
                ))
                .font_size(11.5)
                .foreground(Brush::Solid(TEXT_MUTED))
                .into(),
        );
    }

    for track in &review.tracks {
        let cid = track.content_id.clone();
        let chosen = state.cover_selections.get(&cid).copied();
        let custom_file = state.cover_custom_files.get(&cid);

        let mut cand_views: Vec<View> = Vec::new();

        // Option: Skip
        {
            let is_skip = chosen.is_none() && custom_file.is_none();
            let cid_s = cid.clone();
            let s = sender.clone();
            cand_views.push(
                ToggleButton::new()
                    .content("Skip")
                    .is_checked(Some(is_skip))
                    .on_is_checked_changed(move |_| {
                        let _ = s.send(AppMessage::CoverSelectCandidate {
                            content_id: cid_s.clone(),
                            choice: None,
                        });
                    })
                    .into(),
            );
        }

        // Option: Local embedded / sidecar if present
        if let Some(ref loc) = track.local_source {
            let cid_l = cid.clone();
            let s = sender.clone();
            cand_views.push(
                ToggleButton::new()
                    .content(format!("Local ({loc})"))
                    .is_checked(Some(chosen == Some(-1)))
                    .on_is_checked_changed(move |_| {
                        let _ = s.send(AppMessage::CoverSelectCandidate {
                            content_id: cid_l.clone(),
                            choice: Some(-1),
                        });
                    })
                    .into(),
            );
        }

        // Option: Pick custom image file from Explorer
        {
            let cid_f = cid.clone();
            let s = sender.clone();
            let lbl = custom_file
                .and_then(|p| std::path::Path::new(p).file_name())
                .map(|n| format!("File: {}", n.to_string_lossy()))
                .unwrap_or_else(|| "Choose Image File…".into());
            cand_views.push(
                Button::new()
                    .content(lbl)
                    .on_click(move || {
                        let _ = s.send(AppMessage::CoverPickLocalFile(cid_f.clone()));
                    })
                    .into(),
            );
        }

        // Candidate cards with image preview URL + score + backend badge
        let mut grid_cards: Vec<View> = Vec::new();
        for (i, cand) in track.candidates.iter().enumerate() {
            let idx = i as i32;
            let is_sel = chosen == Some(idx) && custom_file.is_none();
            let cid_c = cid.clone();
            let s = sender.clone();
            let score_col = if cand.score >= STRONG_COVER_SCORE {
                TONE_GOOD
            } else {
                TONE_WARN
            };

            let card = Border::new()
                .width(128.0)
                .padding(Thickness::uniform(6.0))
                .corner_radius(6.0)
                .background(if is_sel {
                    Brush::Solid(BG_SELECTION)
                } else {
                    Brush::Solid(BG_ELEVATED)
                })
                .border_brush(Brush::Solid(if is_sel {
                    ACCENT_BLUE
                } else {
                    BORDER_SUBTLE
                }))
                .border_thickness(Thickness::uniform(if is_sel { 2.0 } else { 1.0 }))
                .on_pointer_pressed(move |p: PointerEventInfo| {
                    if p.is_left_button_pressed {
                        let _ = s.send(AppMessage::CoverSelectCandidate {
                            content_id: cid_c.clone(),
                            choice: Some(idx),
                        });
                    }
                })
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(4.0)
                        .children((
                            {
                                let img_view: View =
                                    if let Some(img) = artwork.get_or_load(&cand.url, 224, || {}) {
                                        Image::new()
                                            .width(112.0)
                                            .height(112.0)
                                            .source_data(img)
                                            .stretch(Stretch::UniformToFill)
                                            .into()
                                    } else {
                                        let loading = artwork.is_loading(&cand.url, 224);
                                        Border::new()
                                            .width(112.0)
                                            .height(112.0)
                                            .corner_radius(4.0)
                                            .background(Brush::Solid(BG_ELEVATED))
                                            .border_brush(Brush::Solid(BORDER_SUBTLE))
                                            .border_thickness(Thickness::uniform(1.0))
                                            .content(
                                                TextBlock::new()
                                                    .text(if loading {
                                                        "Loading…"
                                                    } else {
                                                        "No preview"
                                                    })
                                                    .font_size(10.5)
                                                    .foreground(Brush::Solid(TEXT_MUTED))
                                                    .horizontal_alignment(
                                                        HorizontalAlignment::Center,
                                                    )
                                                    .vertical_alignment(VerticalAlignment::Center),
                                            )
                                            .into()
                                    };
                                img_view
                            },
                            TextBlock::new()
                                .text(&cand.offer_title)
                                .font_size(11.0)
                                .text_trimming(TextTrimming::CharacterEllipsis),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(4.0)
                                .children((
                                    pill(format!("{}%", cand.score), score_col),
                                    TextBlock::new()
                                        .text(&cand.backend)
                                        .font_size(10.5)
                                        .foreground(Brush::Solid(TEXT_MUTED))
                                        .vertical_alignment(VerticalAlignment::Center),
                                )),
                        )),
                )
                .into();
            grid_cards.push(card);
        }

        items.push(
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
                        .children((
                            TextBlock::new()
                                .text(format!("{} — {}", track.title, track.artist))
                                .font_size(13.5),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .children(cand_views),
                            ScrollViewer::new()
                                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Auto)
                                .vertical_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                                .content(
                                    StackPanel::new()
                                        .orientation(Orientation::Horizontal)
                                        .spacing(8.0)
                                        .children(grid_cards),
                                ),
                        )),
                )
                .into(),
        );
    }

    let s_res = sender;
    ContentDialog::new()
        .is_open(true)
        .title(if review.single_track {
            "Choose Cover Art"
        } else {
            "Review Cover Art"
        })
        .primary_button_text(format!("Apply {selected_count} Cover(s)"))
        .secondary_button_text("Later")
        .close_button_text("Cancel")
        .is_primary_button_enabled(selected_count > 0)
        .default_button(ContentDialogButton::Primary)
        .content(
            ScrollViewer::new()
                .width(492.0)
                .max_height(500.0)
                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                .content(
                    Border::new()
                        .width(476.0)
                        .padding(Thickness::new(0.0, 0.0, 14.0, 0.0))
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .spacing(10.0)
                                .children(items),
                        ),
                ),
        )
        .on_closed(move |res: ContentDialogResult| match res {
            ContentDialogResult::Primary => {
                let _ = s_res.send(AppMessage::CoverApply);
            }
            ContentDialogResult::Secondary => {
                let _ = s_res.send(AppMessage::CloseCoverReview);
            }
            _ => {
                let _ = s_res.send(AppMessage::CoverCancel);
            }
        })
}

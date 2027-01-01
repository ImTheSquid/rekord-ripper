//! Right-hand Inspector pane: Single-track (`TrackHeader`, `CueStrip`,
//! `CueListSection`, `BeatGridSection`, `CoverArtSection`, `BetterCopiesSection`,
//! `CopyAnalysisSection`, `PipelineSection`) and Multi-track batch inspector.

use std::sync::Arc;

use rekord_ripper::analysis::CueMark;
use rekord_ripper::format::Origin;
use rekord_ripper::pending::State as PendingState;
use rekord_ripper::phaseit::decoder::DecodeMode;
use rekord_ripper::session::collections::Direction;
use rekord_ripper::session::shop::OfferFetch;
use windows_reactor::*;

use crate::artwork::ArtworkCache;
use crate::core_worker::ResolvedTrackRow;
use crate::messages::AppMessage;
use crate::state::{
    AppState, bpm_text, display_title, format_ms, hot_cue_slot_letter, length_text, source_label,
};
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD,
    TONE_WARN, cue_color, pill, section_header,
};

pub fn build_inspector(
    state: &AppState,
    artwork: &Arc<ArtworkCache>,
    sender: LocalSender<AppMessage>,
) -> View {
    let selected = state.selected_tracks();
    let inner: View = match selected.len() {
        0 => Border::new()
            .padding(Thickness::uniform(24.0))
            .content(
                TextBlock::new()
                    .text("No Selection")
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .into(),
        1 => build_single_inspector(state, selected[0], artwork, sender),
        _ => build_multi_inspector(state, &selected, sender),
    };

    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(1.0, 0.0, 0.0, 0.0))
        .content(ScrollViewer::new().content(inner))
        .into()
}

fn build_single_inspector(
    state: &AppState,
    track: &ResolvedTrackRow,
    artwork: &Arc<ArtworkCache>,
    sender: LocalSender<AppMessage>,
) -> View {
    let row = &track.row;
    let insp = state.inspection.as_ref().filter(|i| i.track_id == row.id);
    let in_deck =
        state.deck_shown && state.deck.loaded_track_id.as_deref() == Some(row.id.as_str());
    let active_marks: Vec<CueMark> = if in_deck {
        state.deck.active_cue_marks()
    } else {
        insp.map(|i| i.cue_marks.clone()).unwrap_or_default()
    };

    let mut sections: Vec<View> = Vec::new();

    // 1. Track Header
    let art_view: View = if let Some(ref p) = track.artwork_path {
        let p_str = p.to_string_lossy();
        if let Some(img) = artwork.get_or_load(&p_str, 144, || {}) {
            Image::new()
                .width(72.0)
                .height(72.0)
                .source_data(img)
                .stretch(Stretch::UniformToFill)
                .into()
        } else {
            art_box()
        }
    } else {
        art_box()
    };

    let mut tags: Vec<View> = vec![pill(
        source_label(row),
        if row.lossless() == Some(true) {
            TONE_GOOD
        } else {
            ACCENT_BLUE
        },
    )];
    if row.present == Some(false) {
        tags.push(pill("Missing", TONE_WARN));
        if row.origin != Origin::Stream {
            let s_rel = sender.clone();
            let rid = row.id.clone();
            tags.push(
                Button::new()
                    .content("Relocate…")
                    .padding(Thickness::xy(8.0, 2.0))
                    .on_click(move || {
                        let _ = s_rel.send(AppMessage::PromptRelocateTrack(rid.clone()));
                    })
                    .into(),
            );
        }
    }
    if row.locked {
        tags.push(pill("Locked", TEXT_MUTED));
    }

    sections.push(
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(12.0)
            .children((
                Border::new()
                    .vertical_alignment(VerticalAlignment::Top)
                    .grid_column(0)
                    .content(art_view),
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(3.0)
                    .children((
                        TextBlock::new()
                            .text(display_title(row))
                            .font_size(15.0)
                            .text_wrapping(TextWrapping::Wrap)
                            .is_text_selection_enabled(true),
                        TextBlock::new()
                            .text(&row.artist)
                            .font_size(12.5)
                            .max_lines(1)
                            .text_trimming(TextTrimming::CharacterEllipsis)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .is_text_selection_enabled(true),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .height(20.0)
                            .spacing(4.0)
                            .children(tags),
                    ))
                    .grid_column(1),
            ))
            .into(),
    );

    // Facts row (BPM, Key, Time, Cues)
    sections.push(
        Grid::new()
            .columns([
                GridLength::Star(1.0),
                GridLength::Star(1.0),
                GridLength::Star(1.0),
                GridLength::Star(1.0),
            ])
            .column_spacing(8.0)
            .children((
                fact("BPM", &bpm_text(row), 0),
                fact("Key", if row.key.is_empty() { "—" } else { &row.key }, 1),
                fact("Time", &length_text(row), 2),
                fact(
                    "Cues",
                    &if row.cue_count > 0 {
                        row.cue_count.to_string()
                    } else {
                        "—".into()
                    },
                    3,
                ),
            ))
            .into(),
    );

    // 2. Cue Timeline Strip (proportional colored ticks)
    if let Some(len_s) = row.length
        && len_s > 0
    {
        sections.push(build_cue_strip(&active_marks, len_s * 1000));
    }

    // 3. Cue List Section
    if !active_marks.is_empty() {
        let mut cue_rows: Vec<View> =
            vec![section_header(format!("Cues ({})", active_marks.len()))];
        for c in &active_marks {
            let col = cue_color(c.kind);
            let badge = hot_cue_slot_letter(c.kind).unwrap_or("MEM");
            let time_str = format_ms(c.ms);
            let tid = row.id.clone();
            let sec = c.ms as f64 / 1000.0;
            let is_hot = c.kind != 0;
            let s_jump = sender.clone();
            let s_del = sender.clone();
            let c_kind = c.kind;
            let c_ms = c.ms;

            let mut row_items: Vec<View> = vec![
                Border::new()
                    .width(36.0)
                    .height(22.0)
                    .padding(Thickness::xy(4.0, 0.0))
                    .vertical_alignment(VerticalAlignment::Center)
                    .corner_radius(3.0)
                    .background(Brush::Solid(col))
                    .content(
                        TextBlock::new()
                            .text(badge)
                            .font_size(11.0)
                            .max_lines(1)
                            .foreground(Brush::Solid(Color::argb(255, 16, 18, 22)))
                            .horizontal_alignment(HorizontalAlignment::Center)
                            .vertical_alignment(VerticalAlignment::Center)
                            .text_alignment(TextAlignment::Center),
                    )
                    .into(),
                Button::new()
                    .content(if let Some(end) = c.end_ms {
                        format!("{time_str} → {}", format_ms(end))
                    } else {
                        time_str
                    })
                    .vertical_alignment(VerticalAlignment::Center)
                    .padding(Thickness::xy(6.0, 2.0))
                    .on_click(move || {
                        let _ = s_jump.send(AppMessage::DeckJumpToCue {
                            track_id: tid.clone(),
                            sec,
                            play: is_hot,
                        });
                    })
                    .into(),
            ];
            if in_deck && state.deck_can_write() {
                row_items.push(
                    Button::new()
                        .content("✕")
                        .vertical_alignment(VerticalAlignment::Center)
                        .padding(Thickness::xy(5.0, 1.0))
                        .on_click(move || {
                            let _ = s_del.send(AppMessage::DeckDeleteCueAt(c_kind, c_ms));
                        })
                        .into(),
                );
            }
            cue_rows.push(
                Border::new()
                    .padding(Thickness::xy(6.0, 4.0))
                    .corner_radius(4.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .children(row_items),
                    )
                    .into(),
            );
        }
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(4.0)
                .children(cue_rows)
                .into(),
        );
    }

    // 4. Beat Grid Section
    {
        let tid_deck = row.id.clone();
        let s_deck = sender.clone();
        let s_an = sender.clone();
        let s_lock = sender.clone();
        let is_locked = row.locked;
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children((
                    section_header("Beat Grid"),
                    Grid::new()
                        .columns([
                            GridLength::Star(1.0),
                            GridLength::Star(1.0),
                            GridLength::Auto,
                        ])
                        .column_spacing(6.0)
                        .children((
                            Button::new()
                                .content("Open in Deck")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .grid_column(0)
                                .on_click(move || {
                                    let _ =
                                        s_deck.send(AppMessage::OpenTrackInDeck(tid_deck.clone()));
                                }),
                            Button::new()
                                .content("Analyze…")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .grid_column(1)
                                .on_click(move || {
                                    let _ = s_an.send(AppMessage::AnalyzeSelected(None));
                                })
                                .tooltip("Analyze Beat Grid with PhaseIt"),
                            Button::new()
                                .content(if is_locked { "Unlock" } else { "Lock" })
                                .grid_column(2)
                                .on_click(move || {
                                    let _ = s_lock.send(AppMessage::SetSelectedLocked(!is_locked));
                                }),
                        )),
                ))
                .into(),
        );
    }

    // 5. Cover Art Section
    {
        let s_fetch = sender.clone();
        let s_copy = sender.clone();
        let s_paste = sender.clone();
        let tid = row.id.clone();
        let has_art = track.artwork_path.is_some();
        let can_paste = state
            .copied_artwork_track_id
            .as_deref()
            .is_some_and(|c| c != row.id.as_str())
            && state.deck_can_write();
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children((
                    section_header("Cover Art"),
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
                        .column_spacing(6.0)
                        .children((
                            Button::new()
                                .content("Fetch Cover…")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .grid_column(0)
                                .on_click(move || {
                                    let _ = s_fetch.send(AppMessage::FetchCoversSelected {
                                        include_existing: true,
                                    });
                                }),
                            Button::new()
                                .content("Copy")
                                .is_enabled(has_art)
                                .grid_column(1)
                                .on_click(move || {
                                    let _ =
                                        s_copy.send(AppMessage::CopyCoverArtSource(tid.clone()));
                                }),
                            Button::new()
                                .content("Paste")
                                .is_enabled(can_paste)
                                .grid_column(2)
                                .on_click(move || {
                                    let _ = s_paste.send(AppMessage::PasteCoverArt);
                                }),
                        )),
                ))
                .into(),
        );
    }

    // 6. Better Copies Section (Shop + Ranked Offers + Queue Local File)
    {
        let mut bc_items: Vec<View> = vec![section_header("Better Copies")];
        let s_shop = sender.clone();
        let s_res = sender.clone();
        let s_loc = sender.clone();
        let tid1 = row.id.clone();
        let tid2 = row.id.clone();
        let tid3 = row.id.clone();
        bc_items.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children((
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(6.0)
                        .children((
                            Button::new()
                                .content("Find Better Copies")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .grid_column(0)
                                .on_click(move || {
                                    let _ = s_shop.send(AppMessage::ShopTrack(tid1.clone()));
                                }),
                            Button::new()
                                .content("Re-search")
                                .grid_column(1)
                                .on_click(move || {
                                    let _ = s_res.send(AppMessage::ResearchTrack(tid2.clone()));
                                }),
                        )),
                    Button::new()
                        .content("Queue Local File…")
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .on_click(move || {
                            let _ = s_loc.send(AppMessage::PickLocalFileForTrack(tid3.clone()));
                        }),
                ))
                .into(),
        );

        if let Some(i) = insp
            && !i.answers.is_empty()
        {
            let summary: Vec<String> = i
                .answers
                .iter()
                .map(|a| {
                    if let Some(ref e) = a.error {
                        format!("{}: {e}", a.backend.label())
                    } else {
                        format!("{}: {}", a.backend.label(), a.offers)
                    }
                })
                .collect();
            bc_items.push(
                TextBlock::new()
                    .text(summary.join(" · "))
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }

        let track_offers: Vec<_> = state
            .offers
            .iter()
            .filter(|o| o.src_id == row.id)
            .take(12)
            .collect();
        for o in track_offers {
            let off = &o.offer.offer;
            let fmts = off
                .formats
                .as_deref()
                .map(|fs| {
                    fs.iter()
                        .map(|f| f.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let price = match &off.pricing {
                rekord_ripper::acquire::Pricing::Flat(p) => format!(" · {p}"),
                rekord_ripper::acquire::Pricing::Free => " · Free".into(),
                rekord_ripper::acquire::Pricing::NameYourPrice { minimum } => match minimum {
                    Some(m) => format!(" · {m}+"),
                    None => " · NYP".into(),
                },
                _ => String::new(),
            };
            let s_fetch = sender.clone();
            let s_open = sender.clone();
            let s_cancel = sender.clone();
            let src_id = o.src_id.clone();
            let src_id2 = o.src_id.clone();
            let iref = off.item_ref.clone();
            let iref2 = off.item_ref.clone();
            let iref3 = off.item_ref.clone();
            let fetchable = off.fetchable();

            let mut btns: Vec<View> = Vec::new();
            match o.fetch {
                OfferFetch::Queued | OfferFetch::Running => {
                    btns.push(
                        Button::new()
                            .content("Cancel")
                            .padding(Thickness::xy(8.0, 2.0))
                            .on_click(move || {
                                let _ = s_cancel.send(AppMessage::CancelFetch(iref3.clone()));
                            })
                            .into(),
                    );
                }
                OfferFetch::Done => {
                    btns.push(pill("Downloaded", TONE_GOOD));
                }
                OfferFetch::None => {
                    if fetchable {
                        btns.push(
                            Button::new()
                                .content("Download")
                                .padding(Thickness::xy(8.0, 2.0))
                                .on_click(move || {
                                    let _ = s_fetch.send(AppMessage::StartFetch {
                                        src_id: src_id.clone(),
                                        item_ref: iref.clone(),
                                        fallback_src: src_id.clone(),
                                    });
                                })
                                .into(),
                        );
                    }
                    if !off.url.is_empty() {
                        btns.push(
                            Button::new()
                                .content("Open")
                                .padding(Thickness::xy(8.0, 2.0))
                                .on_click(move || {
                                    let _ = s_open.send(AppMessage::OpenOffer {
                                        src_id: src_id2.clone(),
                                        item_ref: iref2.clone(),
                                    });
                                })
                                .into(),
                        );
                    }
                }
            }

            bc_items.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(3.0)
                            .children((
                                TextBlock::new()
                                    .text(format!("{} — {}", off.title, off.artist))
                                    .font_size(12.5)
                                    .text_wrapping(TextWrapping::Wrap),
                                TextBlock::new()
                                    .text(format!(
                                        "{}{}{} (score {})",
                                        off.backend().label(),
                                        if fmts.is_empty() {
                                            String::new()
                                        } else {
                                            format!(" · {fmts}")
                                        },
                                        price,
                                        o.offer.match_score
                                    ))
                                    .font_size(11.5)
                                    .foreground(Brush::Solid(TEXT_MUTED)),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(6.0)
                                    .children(btns),
                            )),
                    )
                    .into(),
            );
        }

        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(bc_items)
                .into(),
        );
    }

    // 7. Copy Analysis Section (Suggestions)
    if let Some(i) = insp
        && !i.suggestions.is_empty()
    {
        let mut sug_items: Vec<View> = vec![section_header("Copy Analysis")];
        for sug in &i.suggestions {
            let Some(other) = state.track_by_id(&sug.id) else {
                continue;
            };
            let (src_id, dst_id, btn_label) = match sug.direction {
                Direction::To => (row.id.clone(), sug.id.clone(), "Copy to This Twin"),
                Direction::From => (sug.id.clone(), row.id.clone(), "Copy from This Twin"),
            };
            let s_tx = sender.clone();
            sug_items.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(4.0)
                            .children((
                                TextBlock::new()
                                    .text(format!(
                                        "{} — {}",
                                        display_title(&other.row),
                                        other.row.artist
                                    ))
                                    .font_size(12.5)
                                    .text_wrapping(TextWrapping::Wrap),
                                TextBlock::new()
                                    .text(format!(
                                        "{} · {} · {} cues",
                                        source_label(&other.row),
                                        length_text(&other.row),
                                        other.row.cue_count
                                    ))
                                    .font_size(11.5)
                                    .foreground(Brush::Solid(TEXT_MUTED)),
                                Button::new().content(btn_label).on_click(move || {
                                    let _ = s_tx.send(AppMessage::BuildTransfer {
                                        src_id: src_id.clone(),
                                        dst_ids: vec![dst_id.clone()],
                                    });
                                }),
                            )),
                    )
                    .into(),
            );
        }
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(sug_items)
                .into(),
        );
    }

    // 8. Pipeline Section (Pending Queue entries for this track)
    let entries: Vec<_> = state
        .queue_entries
        .iter()
        .filter(|e| e.src_content_id == row.id)
        .collect();
    if !entries.is_empty() {
        let mut p_items: Vec<View> = vec![section_header("Pending Queue")];
        for e in entries {
            let eid = e.id;
            let s_retry = sender.clone();
            let s_force = sender.clone();
            let s_forget = sender.clone();
            let mut act_btns: Vec<View> = Vec::new();
            if matches!(e.state, PendingState::Rejected | PendingState::Expired) {
                act_btns.push(
                    Button::new()
                        .content("Retry")
                        .on_click(move || {
                            let _ = s_retry.send(AppMessage::RetryEntry(eid));
                        })
                        .into(),
                );
            }
            if matches!(e.state, PendingState::Rejected) {
                act_btns.push(
                    Button::new()
                        .content("Force…")
                        .on_click(move || {
                            let _ = s_force.send(AppMessage::StartForce(eid));
                        })
                        .into(),
                );
            }
            act_btns.push(
                Button::new()
                    .content("Forget")
                    .on_click(move || {
                        let _ = s_forget.send(AppMessage::ForgetEntry(eid));
                    })
                    .into(),
            );
            let fname = e
                .acquired_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| e.acquired_path.display().to_string());
            p_items.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(4.0)
                            .children((
                                TextBlock::new().text(fname).font_size(12.0),
                                TextBlock::new()
                                    .text(state.queue_entry_label(e))
                                    .font_size(11.5)
                                    .foreground(Brush::Solid(
                                        if matches!(e.state, PendingState::Rejected) {
                                            TONE_BAD
                                        } else {
                                            TONE_WARN
                                        },
                                    )),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(6.0)
                                    .children(act_btns),
                            )),
                    )
                    .into(),
            );
        }
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(p_items)
                .into(),
        );
    }

    Border::new()
        .padding(Thickness::uniform(14.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(14.0)
                .children(sections),
        )
        .into()
}

fn build_multi_inspector(
    state: &AppState,
    tracks: &[&ResolvedTrackRow],
    sender: LocalSender<AppMessage>,
) -> View {
    let any_unlocked = tracks.iter().any(|t| !t.row.locked);
    let any_locked = tracks.iter().any(|t| t.row.locked);
    let any_local = tracks.iter().any(|t| t.row.origin != Origin::Stream);

    let s_shop = sender.clone();
    let s_an_auto = sender.clone();
    let s_an_const = sender.clone();
    let s_an_el = sender.clone();
    let s_lock = sender.clone();
    let s_unlock = sender.clone();
    let s_cov = sender.clone();
    let s_del = sender.clone();

    let mut preview_names: Vec<View> = tracks
        .iter()
        .take(12)
        .map(|t| {
            TextBlock::new()
                .text(format!("• {} — {}", display_title(&t.row), t.row.artist))
                .font_size(12.0)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .into()
        })
        .collect();
    if tracks.len() > 12 {
        preview_names.push(
            TextBlock::new()
                .text(format!("… and {} more", tracks.len() - 12))
                .font_size(11.5)
                .foreground(Brush::Solid(TEXT_MUTED))
                .into(),
        );
    }

    let _ = any_local;
    Border::new()
        .padding(Thickness::uniform(14.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(12.0)
                .children((
                    TextBlock::new()
                        .text(format!("{} Tracks Selected", tracks.len()))
                        .font_size(16.0),
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(6.0)
                        .children((
                            Button::new()
                                .content("Find Better Copies")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .on_click(move || {
                                    let _ = s_shop.send(AppMessage::ShopSelected);
                                }),
                            Button::new()
                                .content("Analyze Beat Grids (PhaseIt Auto)…")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .on_click(move || {
                                    let _ = s_an_auto
                                        .send(AppMessage::AnalyzeSelected(Some(DecodeMode::Auto)));
                                }),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .children((
                                    Button::new().content("Constant").on_click(move || {
                                        let _ = s_an_const.send(AppMessage::AnalyzeSelected(Some(
                                            DecodeMode::Constant,
                                        )));
                                    }),
                                    Button::new().content("Elastic").on_click(move || {
                                        let _ = s_an_el.send(AppMessage::AnalyzeSelected(Some(
                                            DecodeMode::Elastic,
                                        )));
                                    }),
                                )),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .children((
                                    Button::new()
                                        .content("Lock All")
                                        .is_enabled(any_unlocked)
                                        .on_click(move || {
                                            let _ =
                                                s_lock.send(AppMessage::SetSelectedLocked(true));
                                        }),
                                    Button::new()
                                        .content("Unlock All")
                                        .is_enabled(any_locked)
                                        .on_click(move || {
                                            let _ =
                                                s_unlock.send(AppMessage::SetSelectedLocked(false));
                                        }),
                                )),
                            Button::new()
                                .content("Fetch Cover Art…")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .on_click(move || {
                                    let _ = s_cov.send(AppMessage::FetchCoversSelected {
                                        include_existing: false,
                                    });
                                }),
                            Button::new()
                                .content("Delete Selected Tracks…")
                                .horizontal_alignment(HorizontalAlignment::Stretch)
                                .is_enabled(state.deck_can_write())
                                .on_click(move || {
                                    let _ = s_del.send(AppMessage::PromptDeleteSelectedTracks);
                                }),
                        )),
                    section_header("Selection"),
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(3.0)
                        .children(preview_names),
                )),
        )
        .into()
}

pub fn build_cue_strip(marks: &[CueMark], length_ms: i64) -> View {
    let mut children: Vec<View> = vec![
        Border::new()
            .height(18.0)
            .corner_radius(4.0)
            .background(Brush::Solid(BG_ELEVATED))
            .into(),
    ];
    let len = length_ms.max(1) as f64;
    // Render each cue marker as a proportional star-positioned bar using a 3-column Grid.
    for m in marks {
        let frac = ((m.ms.max(0) as f64) / len).clamp(0.0, 0.995);
        let col = cue_color(m.kind);
        let left_star = frac.max(0.0001);
        let right_star = (1.0 - frac).max(0.0001);
        children.push(
            Grid::new()
                .height(18.0)
                .columns([
                    GridLength::Star(left_star),
                    GridLength::Pixel(2.5),
                    GridLength::Star(right_star),
                ])
                .children((Border::new().background(Brush::Solid(col)).grid_column(1),))
                .into(),
        );
    }
    Grid::new()
        .height(18.0)
        .children(children)
        .tooltip(if marks.is_empty() {
            "No cues".to_string()
        } else {
            format!("{} cue(s)", marks.len())
        })
}

fn fact(label: &str, value: &str, col: i32) -> View {
    StackPanel::new()
        .orientation(Orientation::Vertical)
        .spacing(1.0)
        .grid_column(col)
        .children((
            TextBlock::new()
                .text(label)
                .font_size(11.0)
                .foreground(Brush::Solid(TEXT_MUTED)),
            TextBlock::new().text(value).font_size(13.0),
        ))
        .into()
}

fn art_box() -> View {
    Border::new()
        .width(72.0)
        .height(72.0)
        .corner_radius(6.0)
        .background(Brush::Solid(BG_ELEVATED))
        .into()
}

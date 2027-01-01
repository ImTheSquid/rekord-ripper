//! Collapsible Rekordbox Export-mode Beat Grid & Cue Deck
//! (1:1 parity with `macos/app/Sources/RekordRipper/GridDeckView.swift`).

use std::sync::Arc;

use rekord_ripper::phaseit::decoder::DecodeMode;
use windows_reactor::*;

use crate::artwork::ArtworkCache;
use crate::messages::AppMessage;
use crate::state::{AppState, DeckCompareMode, DeckEditScope, display_title, slot_index_to_kind};
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD,
    TONE_PURPLE, TONE_WARN, cue_color, pill,
};

#[allow(clippy::too_many_arguments)]
pub fn build_deck(
    state: &AppState,
    artwork: &Arc<ArtworkCache>,
    detail_ref: &ElementRef<SwapChainPanel>,
    overview_ref: &ElementRef<SwapChainPanel>,
    is_playing: bool,
    metronome_on: bool,
    sender: LocalSender<AppMessage>,
) -> View {
    let deck = &state.deck;
    let snap = deck.snapshot.as_ref();
    let track = state.deck_track();
    let has_audio = snap.and_then(|s| s.audio_path.as_ref()).is_some();
    let has_beats = !deck.active_beats().is_empty();
    let can_write = state.deck_can_write();
    let busy = snap.is_some_and(|s| s.loading || s.phaseit_busy);

    // --- Row 1: Header (Artwork, Title/Artist, Pills, Transport, Metronome, Zoom, A/B, Undo/Redo, Analyze) ---
    let art_view: View = if let Some(p) = track.and_then(|t| t.artwork_path.as_ref()) {
        let p_str = p.to_string_lossy();
        if let Some(img) = artwork.get_or_load(&p_str, 68, || {}) {
            Image::new()
                .width(34.0)
                .height(34.0)
                .source_data(img)
                .stretch(Stretch::UniformToFill)
                .into()
        } else {
            art_placeholder()
        }
    } else {
        art_placeholder()
    };

    let mut meta_pills: Vec<View> = Vec::new();
    if let Some(artist) = track
        .map(|t| t.row.artist.as_str())
        .filter(|a| !a.is_empty())
    {
        meta_pills.push(
            TextBlock::new()
                .text(artist)
                .font_size(11.5)
                .max_lines(1)
                .max_width(110.0)
                .vertical_alignment(VerticalAlignment::Center)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_trimming(TextTrimming::CharacterEllipsis)
                .into(),
        );
    }
    let regime = deck.regime_label();
    if !regime.is_empty() {
        let col = if regime == "Constant" {
            ACCENT_BLUE
        } else {
            TONE_PURPLE
        };
        meta_pills.push(pill(regime, col));
    }
    if has_beats {
        meta_pills.push(pill(format!("{}/4", deck.dominant_meter()), TEXT_MUTED));
    }
    let anchor_cnt = deck.active_anchors().len();
    if anchor_cnt > 0 {
        meta_pills.push(pill(
            format!(
                "{anchor_cnt} anchor{}",
                if anchor_cnt == 1 { "" } else { "s" }
            ),
            TONE_PURPLE,
        ));
    }
    if !deck.save_status.is_empty() {
        let sc = if deck.save_status.contains("Saved") {
            TONE_GOOD
        } else {
            TONE_WARN
        };
        meta_pills.push(pill(&deck.save_status, sc));
    } else if !can_write {
        meta_pills.push(pill("Read-only (Rekordbox open)", TONE_WARN));
    }

    let meta_row = ScrollViewer::new()
        .height(20.0)
        .vertical_alignment(VerticalAlignment::Center)
        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Hidden)
        .vertical_scroll_bar_visibility(ScrollBarVisibility::Disabled)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(5.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children(meta_pills),
        );

    let track_info =
        Grid::new()
            .columns([GridLength::Auto, GridLength::Star(1.0)])
            .column_spacing(8.0)
            .vertical_alignment(VerticalAlignment::Center)
            .children((
                Border::new()
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0)
                    .content(art_view),
                Grid::new()
                    .rows([GridLength::Pixel(19.0), GridLength::Pixel(20.0)])
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((
                        TextBlock::new()
                            .text(track.map(|t| display_title(&t.row)).unwrap_or(
                                "Select or double-click a track to inspect its beat grid",
                            ))
                            .font_size(13.0)
                            .max_lines(1)
                            .vertical_alignment(VerticalAlignment::Center)
                            .text_trimming(TextTrimming::CharacterEllipsis)
                            .grid_row(0),
                        meta_row.grid_row(1),
                    ))
                    .grid_column(1),
            ));

    // Holdable Pioneer CDJ CUE button
    let s_cd = sender.clone();
    let s_cu = sender.clone();
    let s_cl = sender.clone();
    let cue_btn = Border::new()
        .height(32.0)
        .min_width(48.0)
        .padding(Thickness::xy(10.0, 0.0))
        .vertical_alignment(VerticalAlignment::Center)
        .corner_radius(4.0)
        .background(Brush::Solid(Color::argb(48, 255, 148, 32)))
        .border_brush(Brush::Solid(TONE_WARN))
        .border_thickness(Thickness::uniform(1.0))
        .capture_pointer_on_press(true)
        .on_pointer_pressed(move |p: PointerEventInfo| {
            if p.is_left_button_pressed && has_audio {
                let _ = s_cd.send(AppMessage::DeckCueDown);
            }
        })
        .on_pointer_released(move |_: PointerEventInfo| {
            let _ = s_cu.send(AppMessage::DeckCueUp);
        })
        .on_pointer_capture_lost(move || {
            let _ = s_cl.send(AppMessage::DeckCueUp);
        })
        .content(
            TextBlock::new()
                .text("CUE")
                .font_size(12.0)
                .foreground(Brush::Solid(TONE_WARN))
                .horizontal_alignment(HorizontalAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .text_alignment(TextAlignment::Center),
        )
        .tooltip("CDJ CUE (hold C to preview, tap while paused to set cue point)");

    let s_play = sender.clone();
    let s_met = sender.clone();
    let s_mvol = sender.clone();
    let s_zo = sender.clone();
    let s_zi = sender.clone();
    let transport = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(6.0)
        .vertical_alignment(VerticalAlignment::Center)
        .children((
            Button::new()
                .content(
                    TextBlock::new()
                        .text(if is_playing { "\u{E769}" } else { "\u{E768}" })
                        .font_family("Segoe Fluent Icons, Segoe MDL2 Assets")
                        .font_size(13.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center),
                )
                .width(36.0)
                .height(32.0)
                .vertical_alignment(VerticalAlignment::Center)
                .is_enabled(has_audio)
                .padding(Thickness::uniform(0.0))
                .on_click(move || {
                    let _ = s_play.send(AppMessage::DeckTogglePlay);
                })
                .tooltip(
                    "Play / Pause (Space) · Beat Jump: ← / → (±1 beat), Shift+← / → (±8 beats)",
                ),
            cue_btn,
            ToggleButton::new()
                .content("♩")
                .height(32.0)
                .vertical_alignment(VerticalAlignment::Center)
                .is_checked(Some(metronome_on))
                .is_enabled(has_beats)
                .on_is_checked_changed(move |_| {
                    let _ = s_met.send(AppMessage::DeckToggleMetronome);
                })
                .tooltip("Toggle phase-locked beat-grid metronome"),
            Slider::new()
                .width(64.0)
                .vertical_alignment(VerticalAlignment::Center)
                .minimum(0.0)
                .maximum(1.0)
                .step_frequency(0.05)
                .value(state.prefs.metronome_volume as f64)
                .is_enabled(has_beats)
                .on_value_changed(move |v: f64| {
                    let _ = s_mvol.send(AppMessage::DeckMetronomeVolume(v as f32));
                })
                .tooltip("Metronome volume"),
            TextBlock::new()
                .text(&state.playhead_label)
                .font_family("Consolas")
                .font_size(12.0)
                .width(96.0)
                .text_alignment(TextAlignment::Center)
                .vertical_alignment(VerticalAlignment::Center)
                .margin(Thickness::xy(2.0, 0.0)),
            Button::new()
                .content("−")
                .height(32.0)
                .vertical_alignment(VerticalAlignment::Center)
                .padding(Thickness::xy(8.0, 0.0))
                .on_click(move || {
                    let _ = s_zo.send(AppMessage::DeckZoomOut);
                })
                .tooltip("Zoom Out"),
            Button::new()
                .content("+")
                .height(32.0)
                .vertical_alignment(VerticalAlignment::Center)
                .padding(Thickness::xy(8.0, 0.0))
                .on_click(move || {
                    let _ = s_zi.send(AppMessage::DeckZoomIn);
                })
                .tooltip("Zoom In"),
        ));

    // A/B compare, Undo/Redo, Analyze + mode menu
    let mut actions_children: Vec<View> = Vec::new();
    if deck.has_comparison() {
        let s_orig = sender.clone();
        let s_edit = sender.clone();
        let orig_on = deck.compare_mode == DeckCompareMode::Original;
        let edit_label = if deck.has_phaseit_result() {
            "PhaseIt"
        } else {
            "Edited"
        };
        actions_children.push(
            ToggleButton::new()
                .content("Original")
                .is_checked(Some(orig_on))
                .on_is_checked_changed(move |_| {
                    let _ = s_orig.send(AppMessage::DeckSetCompareMode(DeckCompareMode::Original));
                })
                .into(),
        );
        actions_children.push(
            ToggleButton::new()
                .content(edit_label)
                .is_checked(Some(!orig_on))
                .on_is_checked_changed(move |_| {
                    let _ = s_edit.send(AppMessage::DeckSetCompareMode(DeckCompareMode::Edited));
                })
                .into(),
        );
    }

    let s_undo = sender.clone();
    let s_redo = sender.clone();
    let s_an = sender.clone();
    let s_mode = sender.clone();
    let mode_label = match deck.phaseit_mode {
        DecodeMode::Auto => "Auto",
        DecodeMode::Constant => "Constant",
        DecodeMode::Elastic => "Elastic",
    };
    actions_children.extend([
        Button::new()
            .content("↶")
            .height(32.0)
            .vertical_alignment(VerticalAlignment::Center)
            .is_enabled(deck.can_undo())
            .padding(Thickness::xy(7.0, 0.0))
            .on_click(move || {
                let _ = s_undo.send(AppMessage::DeckUndo);
            })
            .tooltip("Undo Deck Edit (Ctrl+Z)"),
        Button::new()
            .content("↷")
            .height(32.0)
            .vertical_alignment(VerticalAlignment::Center)
            .is_enabled(deck.can_redo())
            .padding(Thickness::xy(7.0, 0.0))
            .on_click(move || {
                let _ = s_redo.send(AppMessage::DeckRedo);
            })
            .tooltip("Redo Deck Edit (Ctrl+Shift+Z)"),
        DropDownButton::new()
            .height(32.0)
            .vertical_alignment(VerticalAlignment::Center)
            .content(format!("Mode: {mode_label}"))
            .menu(Menu::new(
                [
                    MenuItem::item("auto", "Auto (detect constant vs elastic)"),
                    MenuItem::item("constant", "Constant BPM"),
                    MenuItem::item("elastic", "Elastic (tempo changes)"),
                ],
                move |k: Key| match k.as_str() {
                    Some("auto") => {
                        let _ = s_mode.send(AppMessage::DeckSetPhaseItMode(DecodeMode::Auto));
                    }
                    Some("constant") => {
                        let _ = s_mode.send(AppMessage::DeckSetPhaseItMode(DecodeMode::Constant));
                    }
                    Some("elastic") => {
                        let _ = s_mode.send(AppMessage::DeckSetPhaseItMode(DecodeMode::Elastic));
                    }
                    _ => {}
                },
            )),
        Button::new()
            .content(if snap.is_some_and(|s| s.phaseit_busy) {
                "Analyzing…"
            } else {
                "Analyze"
            })
            .height(32.0)
            .min_width(76.0)
            .vertical_alignment(VerticalAlignment::Center)
            .is_enabled(track.is_some() && !busy)
            .padding(Thickness::xy(10.0, 0.0))
            .on_click(move || {
                let _ = s_an.send(AppMessage::DeckAnalyzeNow);
            })
            .into(),
    ]);

    let header_row = Grid::new()
        .height(40.0)
        .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
        .column_spacing(10.0)
        .children((
            track_info.grid_column(0),
            transport.grid_column(1),
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .vertical_alignment(VerticalAlignment::Center)
                .children(actions_children)
                .grid_column(2),
        ));

    // --- Row 2: Detail & Overview D3D11 SwapChainPanels + optional loading/error overlay ---
    let s_dp = sender.clone();
    let s_dm = sender.clone();
    let s_dr = sender.clone();
    let s_dl = sender.clone();
    let detail_panel = Border::new()
        .height(92.0)
        .corner_radius(4.0)
        .capture_pointer_on_press(true)
        .on_pointer_pressed(move |p: PointerEventInfo| {
            if p.is_left_button_pressed {
                let _ = s_dp.send(AppMessage::DeckScrubDetailStart(p.x));
            }
        })
        .on_pointer_moved(move |p: PointerEventInfo| {
            if p.is_captured || p.is_left_button_pressed {
                let _ = s_dm.send(AppMessage::DeckScrubDetailMove(p.x));
            }
        })
        .on_pointer_released(move |_: PointerEventInfo| {
            let _ = s_dr.send(AppMessage::DeckScrubEnd);
        })
        .on_pointer_capture_lost(move || {
            let _ = s_dl.send(AppMessage::DeckScrubEnd);
        })
        .content(SwapChainPanel::new().element_ref(detail_ref));

    let s_op = sender.clone();
    let s_om = sender.clone();
    let s_or = sender.clone();
    let s_ol = sender.clone();
    let overview_panel = Border::new()
        .height(28.0)
        .corner_radius(4.0)
        .capture_pointer_on_press(true)
        .on_pointer_pressed(move |p: PointerEventInfo| {
            if p.is_left_button_pressed {
                let _ = s_op.send(AppMessage::DeckScrubOverviewStart(p.x));
            }
        })
        .on_pointer_moved(move |p: PointerEventInfo| {
            if p.is_captured || p.is_left_button_pressed {
                let _ = s_om.send(AppMessage::DeckScrubOverviewMove(p.x));
            }
        })
        .on_pointer_released(move |_: PointerEventInfo| {
            let _ = s_or.send(AppMessage::DeckScrubEnd);
        })
        .on_pointer_capture_lost(move || {
            let _ = s_ol.send(AppMessage::DeckScrubEnd);
        })
        .content(SwapChainPanel::new().element_ref(overview_ref));

    let mut wf_layers: Vec<View> = vec![
        StackPanel::new()
            .orientation(Orientation::Vertical)
            .spacing(4.0)
            .children((detail_panel, overview_panel))
            .into(),
    ];
    if busy {
        let msg = if snap.is_some_and(|s| s.phaseit_busy) {
            "Running PhaseIt beat-grid inference…"
        } else {
            "Decoding waveform & beat grid…"
        };
        wf_layers.push(
            Border::new()
                .background(Brush::Solid(Color::argb(140, 12, 14, 18)))
                .corner_radius(4.0)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(8.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .vertical_alignment(VerticalAlignment::Center)
                        .children((
                            ProgressRing::new().width(18.0).height(18.0).is_active(true),
                            TextBlock::new().text(msg).font_size(12.5),
                        )),
                )
                .into(),
        );
    } else if let Some(err) = snap
        .and_then(|s| s.error.as_ref())
        .filter(|e| !e.is_empty())
    {
        wf_layers.push(
            Border::new()
                .padding(Thickness::xy(8.0, 4.0))
                .vertical_alignment(VerticalAlignment::Bottom)
                .background(Brush::Solid(Color::argb(190, 60, 18, 18)))
                .content(
                    TextBlock::new()
                        .text(err.as_str())
                        .font_size(11.5)
                        .foreground(Brush::Solid(TONE_BAD)),
                )
                .into(),
        );
    }
    let waveform_area = Grid::new().children(wf_layers);

    // --- Row 3: Cue Toolbar (Quantize Q, Hot Cue pads A..H, Memory M, Del, Prev/Next) ---
    let mut cue_row_items: Vec<View> = Vec::new();
    let s_q = sender.clone();
    cue_row_items.push(
        ToggleButton::new()
            .content("Q")
            .is_checked(Some(state.prefs.deck_quantize))
            .on_is_checked_changed(move |_| {
                let _ = s_q.send(AppMessage::DeckToggleQuantize);
            })
            .tooltip("Toggle Beat Quantize for Cue Placement (Q)"),
    );

    let letters = ["A", "B", "C", "D", "E", "F", "G", "H"];
    for (idx, letter) in letters.iter().enumerate() {
        let slot = idx + 1;
        let kind = slot_index_to_kind(slot);
        let existing = deck.working_cues.iter().find(|c| c.kind == kind);
        let col = cue_color(kind);
        let bg = if existing.is_some() {
            Brush::Solid(Color::argb(210, col.r, col.g, col.b))
        } else {
            Brush::Solid(BG_ELEVATED)
        };
        let fg = if existing.is_some() {
            Brush::Solid(Color::argb(255, 16, 18, 22))
        } else {
            Brush::Solid(TEXT_MUTED)
        };
        let s_press = sender.clone();
        let s_del = sender.clone();
        let tip = if let Some(c) = existing {
            format!(
                "Hot Cue {letter} ({}) — Click or press {slot} to jump & play; Right-click or Shift+Click to delete",
                crate::state::format_ms(c.in_msec)
            )
        } else {
            format!("Hot Cue {letter} — Click or press {slot} to set at playhead")
        };
        let pad = Border::new()
            .width(30.0)
            .height(22.0)
            .corner_radius(4.0)
            .background(bg)
            .border_brush(Brush::Solid(Color::argb(140, col.r, col.g, col.b)))
            .border_thickness(Thickness::uniform(1.0))
            .on_pointer_pressed(move |p: PointerEventInfo| {
                if p.is_left_button_pressed {
                    if p.modifiers.contains(InputModifiers::SHIFT) {
                        let _ = s_press.send(AppMessage::DeckDeleteHotCue(slot));
                    } else {
                        let _ = s_press.send(AppMessage::DeckPressHotCue(slot));
                    }
                }
            })
            .content(
                TextBlock::new()
                    .text(*letter)
                    .font_size(11.5)
                    .foreground(fg)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .menu(Menu::new(
                [if existing.is_some() {
                    MenuItem::item("del", format!("Delete Hot Cue {letter}"))
                } else {
                    MenuItem::disabled("del", format!("Delete Hot Cue {letter}"))
                }],
                move |_| {
                    let _ = s_del.send(AppMessage::DeckDeleteHotCue(slot));
                },
            ))
            .tooltip(tip);
        cue_row_items.push(pad);
    }

    let s_mem = sender.clone();
    let s_del_near = sender.clone();
    let s_prev = sender.clone();
    let s_next = sender.clone();
    cue_row_items.extend([
        Button::new()
            .content("+ Memory (M)")
            .is_enabled(has_audio && can_write)
            .padding(Thickness::xy(8.0, 2.0))
            .on_click(move || {
                let _ = s_mem.send(AppMessage::DeckAddMemoryCue);
            })
            .into(),
        Button::new()
            .content("Del Cue")
            .is_enabled(has_audio && can_write && !deck.working_cues.is_empty())
            .padding(Thickness::xy(8.0, 2.0))
            .on_click(move || {
                let _ = s_del_near.send(AppMessage::DeckDeleteCueNearPlayhead);
            })
            .into(),
        Button::new()
            .content("◀ Cue")
            .is_enabled(has_audio && !deck.working_cues.is_empty())
            .padding(Thickness::xy(7.0, 2.0))
            .on_click(move || {
                let _ = s_prev.send(AppMessage::DeckPrevCue);
            })
            .into(),
        Button::new()
            .content("Cue ▶")
            .is_enabled(has_audio && !deck.working_cues.is_empty())
            .padding(Thickness::xy(7.0, 2.0))
            .on_click(move || {
                let _ = s_next.send(AppMessage::DeckNextCue);
            })
            .into(),
    ]);

    let cue_toolbar = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(5.0)
        .children(cue_row_items);

    // --- Row 4: Grid-Edit Toolbar ---
    let can_edit_grid = has_beats && can_write;
    let whole_on = deck.edit_scope == DeckEditScope::WholeTrack;
    let s_whole = sender.clone();
    let s_from = sender.clone();
    let s_bar1 = sender.clone();
    let s_m10 = sender.clone();
    let s_m1 = sender.clone();
    let s_p1 = sender.clone();
    let s_p10 = sender.clone();
    let s_sb_l = sender.clone();
    let s_sb_r = sender.clone();
    let s_bm = sender.clone();
    let s_bp = sender.clone();
    let s_btxt = sender.clone();
    let s_bapp = sender.clone();
    let s_half = sender.clone();
    let s_dbl = sender.clone();
    let s_aadd = sender.clone();
    let s_arem = sender.clone();

    let grid_items: Vec<View> = vec![
        ToggleButton::new()
            .content("Whole")
            .is_checked(Some(whole_on))
            .on_is_checked_changed(move |_| {
                let _ = s_whole.send(AppMessage::DeckSetEditScope(DeckEditScope::WholeTrack));
            })
            .tooltip("Edit Whole Track"),
        ToggleButton::new()
            .content("From Here")
            .is_checked(Some(!whole_on))
            .on_is_checked_changed(move |_| {
                let _ = s_from.send(AppMessage::DeckSetEditScope(DeckEditScope::FromHere));
            })
            .tooltip("Edit From Playhead Position Onward"),
        Button::new()
            .content("Bar 1")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_bar1.send(AppMessage::DeckSetBar1);
            })
            .tooltip("Set 1st Beat of Bar at Playhead"),
        Button::new()
            .content("−10")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_m10.send(AppMessage::DeckNudgeMs(-10.0));
            })
            .tooltip("Shift Grid −10 ms"),
        Button::new()
            .content("−1")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_m1.send(AppMessage::DeckNudgeMs(-1.0));
            })
            .tooltip("Shift Grid −1 ms"),
        Button::new()
            .content("+1")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_p1.send(AppMessage::DeckNudgeMs(1.0));
            })
            .tooltip("Shift Grid +1 ms"),
        Button::new()
            .content("+10")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_p10.send(AppMessage::DeckNudgeMs(10.0));
            })
            .tooltip("Shift Grid +10 ms"),
        Button::new()
            .content("◀")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_sb_l.send(AppMessage::DeckShiftBeats(-1));
            })
            .tooltip("Shift Phase −1 Beat"),
        Button::new()
            .content("▶")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_sb_r.send(AppMessage::DeckShiftBeats(1));
            })
            .tooltip("Shift Phase +1 Beat"),
        Button::new()
            .content("−")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_bm.send(AppMessage::DeckNudgeBpm(-0.1));
            })
            .tooltip("Decrease BPM by 0.1"),
        Border::new()
            .on_got_focus({
                let s = sender.clone();
                move |_: FocusEventInfo| {
                    let _ = s.send(AppMessage::SetTextInputFocused(true));
                }
            })
            .on_lost_focus({
                let s = sender.clone();
                move |_: FocusEventInfo| {
                    let _ = s.send(AppMessage::SetTextInputFocused(false));
                }
            })
            .content(
                TextBox::new()
                    .width(62.0)
                    .placeholder_text("BPM")
                    .text(deck.bpm_input.as_str())
                    .is_enabled(can_edit_grid)
                    .on_text_changed(move |t: std::rc::Rc<str>| {
                        let _ = s_btxt.send(AppMessage::DeckBpmTextChanged(t.to_string()));
                    }),
            )
            .into(),
        Button::new()
            .content("✓")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_bapp.send(AppMessage::DeckApplyBpmInput);
            })
            .tooltip("Apply Typed BPM"),
        Button::new()
            .content("+")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_bp.send(AppMessage::DeckNudgeBpm(0.1));
            })
            .tooltip("Increase BPM by 0.1"),
        Button::new()
            .content("÷2")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_half.send(AppMessage::DeckHalfBpm);
            })
            .tooltip("Halve BPM (÷2)"),
        Button::new()
            .content("×2")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(5.0, 2.0))
            .on_click(move || {
                let _ = s_dbl.send(AppMessage::DeckDoubleBpm);
            })
            .tooltip("Double BPM (×2)"),
        Button::new()
            .content("+Anc")
            .is_enabled(can_edit_grid)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_aadd.send(AppMessage::DeckAddAnchor);
            })
            .tooltip("Add Split Anchor at Playhead"),
        Button::new()
            .content("−Anc")
            .is_enabled(can_edit_grid && anchor_cnt > 1)
            .padding(Thickness::xy(6.0, 2.0))
            .on_click(move || {
                let _ = s_arem.send(AppMessage::DeckRemoveAnchor);
            })
            .tooltip("Remove Split Anchor near Playhead"),
    ];

    let grid_toolbar = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(3.0)
        .children(grid_items);

    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
        .padding(Thickness::xy(10.0, 8.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children((
                    header_row,
                    waveform_area,
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .content(cue_toolbar),
                    ScrollViewer::new()
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Auto)
                        .vertical_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .content(grid_toolbar),
                )),
        )
        .into()
}

fn art_placeholder() -> View {
    Border::new()
        .width(34.0)
        .height(34.0)
        .corner_radius(4.0)
        .background(Brush::Solid(BG_ELEVATED))
        .into()
}

//! Virtualized 10-column Library Table (`#`, Artwork, Title, Artist, BPM, Key,
//! Time, Source, Cues, Upgrade) backed by `ItemsRepeater::virtual_source`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use windows_reactor::*;

use crate::artwork::ArtworkCache;
use crate::messages::AppMessage;
use crate::state::{AppState, MoveDir, bpm_text, display_title, length_text, source_label};
use crate::ui::{
    BG_ELEVATED, BG_ROW_ALT, BG_SELECTION, BORDER_SUBTLE, TEXT_MUTED, TONE_GOOD, TONE_WARN,
};

pub fn build_library_table(
    state: &AppState,
    artwork: &Arc<ArtworkCache>,
    sender: LocalSender<AppMessage>,
) -> View {
    let show_pos = state.is_playlist_scope();
    let sorts = state.active_sorts();
    let primary_sort = sorts.first().cloned();

    let col_widths = table_columns(show_pos);

    let sort_btn = |col: &'static str, title: &'static str, grid_col: i32| {
        let arrow = primary_sort
            .as_ref()
            .filter(|s| s.column == col)
            .map(|s| if s.forward { " ▲" } else { " ▼" })
            .unwrap_or("");
        let s = sender.clone();
        Button::new()
            .content(format!("{title}{arrow}"))
            .horizontal_alignment(HorizontalAlignment::Stretch)
            .padding(Thickness::xy(6.0, 4.0))
            .grid_column(grid_col)
            .on_click(move || {
                let _ = s.send(AppMessage::SortBy(col.into()));
            })
    };

    let pos_col: View = if show_pos {
        sort_btn("position", "#", 0).into()
    } else {
        Border::new().grid_column(0).into()
    };
    let header_children: Vec<View> = vec![
        pos_col,
        TextBlock::new().text("").grid_column(1).into(),
        sort_btn("title", "Title", 2).into(),
        sort_btn("artist", "Artist", 3).into(),
        sort_btn("bpm", "BPM", 4).into(),
        sort_btn("key", "Key", 5).into(),
        sort_btn("time", "Time", 6).into(),
        sort_btn("source", "Source", 7).into(),
        sort_btn("cues", "Cues", 8).into(),
        TextBlock::new()
            .text("Upgrade")
            .font_size(12.0)
            .foreground(Brush::Solid(TEXT_MUTED))
            .vertical_alignment(VerticalAlignment::Center)
            .margin(Thickness::xy(6.0, 0.0))
            .grid_column(9)
            .into(),
    ];

    let header = Border::new()
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
        .padding(Thickness::xy(6.0, 2.0))
        .content(
            Grid::new()
                .columns(col_widths.clone())
                .column_spacing(6.0)
                .children(header_children),
        );

    let rows_rc = Rc::clone(&state.rows);
    let sorted_rc = Rc::clone(&state.sorted_rows);
    let sorted_for_key = Rc::clone(&state.sorted_rows);
    let rows_for_key = Rc::clone(&state.rows);
    let selection: Rc<HashSet<String>> = Rc::new(state.selection.clone());
    let art_cache = Arc::clone(artwork);
    let art_rev = artwork.revision();
    let in_playlist = state.is_playlist_scope();
    let can_reorder = state.can_reorder_playlist();
    let copied_art = state.copied_artwork_track_id.clone();
    let can_write = state.deck_can_write();

    // Precompute upgrade labels for visible rows so row rendering stays O(1).
    let upgrade_map: Rc<Vec<String>> = Rc::new(
        state
            .sorted_rows
            .iter()
            .map(|e| state.upgrade_summary_for(&state.rows[e.row_index].row.id))
            .collect(),
    );

    let rev = state
        .table_rev
        .wrapping_mul(31)
        .wrapping_add(art_rev)
        .wrapping_add(state.selection.len() as u64 * 17)
        .wrapping_add(state.offers.len() as u64 * 13)
        .wrapping_add(state.queue_entries.len() as u64 * 7);

    let source = VirtualSource::new(
        rev,
        sorted_rc.len(),
        move |pos| {
            let entry = &sorted_for_key[pos];
            Key::from(rows_for_key[entry.row_index].row.id.as_str())
        },
        move |pos| {
            let entry = &sorted_rc[pos];
            let resolved = &rows_rc[entry.row_index];
            let row = &resolved.row;
            let track_id = row.id.clone();
            let is_sel = selection.contains(&track_id);
            let upgrade = &upgrade_map[pos];

            let art_view: View = if let Some(ref p) = resolved.artwork_path {
                let p_str = p.to_string_lossy();
                if let Some(img) = art_cache.get_or_load(&p_str, 48, || {}) {
                    Image::new()
                        .width(22.0)
                        .height(22.0)
                        .source_data(img)
                        .stretch(Stretch::UniformToFill)
                        .into()
                } else {
                    Border::new()
                        .width(22.0)
                        .height(22.0)
                        .corner_radius(3.0)
                        .background(Brush::Solid(BG_ELEVATED))
                        .into()
                }
            } else {
                Border::new()
                    .width(22.0)
                    .height(22.0)
                    .corner_radius(3.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .into()
            };

            let src_text = source_label(row);
            let src_color = if row.present == Some(false) {
                TONE_WARN
            } else if row.lossless() == Some(true) {
                TONE_GOOD
            } else {
                TEXT_MUTED
            };

            let cues_text = if row.cue_count > 0 {
                format!("{}{}", row.cue_count, if row.locked { " 🔒" } else { "" })
            } else if row.locked {
                "🔒".into()
            } else {
                "—".into()
            };

            let s_press = sender.clone();
            let s_dbl = sender.clone();
            let s_drop = sender.clone();
            let s_ctx = sender.clone();
            let id_press = track_id.clone();
            let id_dbl = track_id.clone();
            let id_drop = track_id.clone();
            let id_ctx = track_id.clone();
            let has_art = resolved.artwork_path.is_some();
            let is_locked = row.locked;
            let is_stream = row.origin == rekord_ripper::format::Origin::Stream;
            let is_missing = row.present == Some(false) && !is_stream;
            let can_paste =
                copied_art.as_deref().is_some_and(|c| c != id_ctx.as_str()) && can_write;

            let mut ctx_items = vec![
                MenuItem::item("deck", "Open in Beat Grid Deck"),
                MenuItem::separator("r_sep0"),
                MenuItem::item("shop", "Find Better Copies"),
                MenuItem::item("analyze", "Analyze Beat Grid (PhaseIt)…"),
                MenuItem::item(
                    "toggle_lock",
                    if is_locked {
                        "Unlock Analysis"
                    } else {
                        "Lock Analysis"
                    },
                ),
                MenuItem::separator("r_sep1"),
                MenuItem::item("fetch_cover", "Fetch Cover Art…"),
                if has_art {
                    MenuItem::item("copy_art", "Copy Cover Art")
                } else {
                    MenuItem::disabled("copy_art", "Copy Cover Art")
                },
                if can_paste {
                    MenuItem::item("paste_art", "Paste Cover Art")
                } else {
                    MenuItem::disabled("paste_art", "Paste Cover Art")
                },
                MenuItem::item("queue_local", "Queue Local Audio File…"),
            ];
            if is_missing {
                ctx_items.push(MenuItem::item("relocate", "Relocate…"));
                ctx_items.push(MenuItem::item(
                    "auto_relocate",
                    "Auto Relocate Missing File…",
                ));
            }
            if in_playlist {
                ctx_items.push(MenuItem::separator("r_sep2"));
                if can_reorder {
                    ctx_items.push(MenuItem::item("move_up", "Move Up"));
                    ctx_items.push(MenuItem::item("move_down", "Move Down"));
                }
                ctx_items.push(MenuItem::item("remove_pl", "Remove from Playlist"));
            }
            ctx_items.push(MenuItem::separator("r_sep3"));
            ctx_items.push(MenuItem::item("delete", "Delete from Library…"));

            let ctx_menu = Menu::new(ctx_items, move |key: Key| match key.as_str() {
                Some("deck") => {
                    let _ = s_ctx.send(AppMessage::OpenTrackInDeck(id_ctx.clone()));
                }
                Some("shop") => {
                    let _ = s_ctx.send(AppMessage::ShopTrack(id_ctx.clone()));
                }
                Some("analyze") => {
                    let _ = s_ctx.send(AppMessage::AnalyzeSelected(None));
                }
                Some("toggle_lock") => {
                    let _ = s_ctx.send(AppMessage::SetSelectedLocked(!is_locked));
                }
                Some("fetch_cover") => {
                    let _ = s_ctx.send(AppMessage::FetchCoversSelected {
                        include_existing: true,
                    });
                }
                Some("copy_art") => {
                    let _ = s_ctx.send(AppMessage::CopyCoverArtSource(id_ctx.clone()));
                }
                Some("paste_art") => {
                    let _ = s_ctx.send(AppMessage::PasteCoverArt);
                }
                Some("queue_local") => {
                    let _ = s_ctx.send(AppMessage::PickLocalFileForTrack(id_ctx.clone()));
                }
                Some("relocate") => {
                    let _ = s_ctx.send(AppMessage::PromptRelocateTrack(id_ctx.clone()));
                }
                Some("auto_relocate") => {
                    let _ = s_ctx.send(AppMessage::PromptAutoRelocate(vec![id_ctx.clone()]));
                }
                Some("move_up") => {
                    let _ = s_ctx.send(AppMessage::MoveSelectedTracks(MoveDir::Up));
                }
                Some("move_down") => {
                    let _ = s_ctx.send(AppMessage::MoveSelectedTracks(MoveDir::Down));
                }
                Some("remove_pl") => {
                    let _ = s_ctx.send(AppMessage::RemoveSelectedFromPlaylist);
                }
                Some("delete") => {
                    let _ = s_ctx.send(AppMessage::PromptDeleteSelectedTracks);
                }
                _ => {}
            });

            Border::new()
                .height(28.0)
                .padding(Thickness::xy(6.0, 2.0))
                .background(if is_sel {
                    Brush::Solid(BG_SELECTION)
                } else if pos % 2 == 1 {
                    Brush::Solid(BG_ROW_ALT)
                } else {
                    Brush::Solid(Color::argb(0, 0, 0, 0))
                })
                .drop_policy(
                    DragDropPolicy::new()
                        .storage_items(
                            DragDropAction::new(DragDropOperation::Copy)
                                .caption("Queue audio file for this track"),
                        )
                        .text(
                            DragDropAction::new(DragDropOperation::Copy)
                                .caption("Copy cues/analysis onto track"),
                        ),
                )
                .on_drop(move |data: DroppedData| match data {
                    DroppedData::StorageItems(items) => {
                        let paths: Vec<PathBuf> = items
                            .into_iter()
                            .filter(|i| !i.path.is_empty())
                            .map(|i| PathBuf::from(i.path))
                            .collect();
                        if !paths.is_empty() {
                            let _ = s_drop.send(AppMessage::DropFilesOnTrack {
                                src_id: id_drop.clone(),
                                paths,
                            });
                        }
                    }
                    DroppedData::Text(text) => {
                        let dsts: Vec<String> = text
                            .split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && *s != id_drop.as_str())
                            .map(str::to_owned)
                            .collect();
                        if !dsts.is_empty() {
                            let _ = s_drop.send(AppMessage::DropTracksOnTrack {
                                src_id: id_drop.clone(),
                                dst_ids: dsts,
                            });
                        }
                    }
                    DroppedData::Unsupported => {}
                })
                .on_pointer_pressed(move |p: PointerEventInfo| {
                    if p.is_left_button_pressed || p.is_right_button_pressed {
                        let _ = s_press.send(AppMessage::SelectTrack {
                            id: id_press.clone(),
                            ctrl: p.modifiers.contains(InputModifiers::CONTROL),
                            shift: p.modifiers.contains(InputModifiers::SHIFT),
                        });
                    }
                })
                .on_double_tapped(move || {
                    let _ = s_dbl.send(AppMessage::OpenTrackInDeck(id_dbl.clone()));
                })
                .content(
                    Grid::new()
                        .columns(col_widths.clone())
                        .column_spacing(6.0)
                        .children((
                            TextBlock::new()
                                .text(if show_pos {
                                    format!("{}", entry.position)
                                } else {
                                    String::new()
                                })
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            Border::new()
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(1)
                                .content(art_view),
                            TextBlock::new()
                                .text(display_title(row))
                                .font_size(13.0)
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(2),
                            TextBlock::new()
                                .text(&row.artist)
                                .font_size(12.5)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(3),
                            TextBlock::new()
                                .text(bpm_text(row))
                                .font_size(12.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(4),
                            TextBlock::new()
                                .text(if row.key.is_empty() { "—" } else { &row.key })
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(5),
                            TextBlock::new()
                                .text(length_text(row))
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(6),
                            TextBlock::new()
                                .text(src_text)
                                .font_size(12.0)
                                .foreground(Brush::Solid(src_color))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(7),
                            TextBlock::new()
                                .text(cues_text)
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(8),
                            TextBlock::new()
                                .text(upgrade.as_str())
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(9),
                        )),
                )
                .menu(ctx_menu)
        },
    );

    let body: View = if state.sorted_rows.is_empty() {
        Border::new()
            .padding(Thickness::uniform(28.0))
            .content(
                TextBlock::new()
                    .text(if state.rows.is_empty() {
                        "Loading Rekordbox library…"
                    } else {
                        "No tracks match this filter."
                    })
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center),
            )
            .into()
    } else {
        ScrollViewer::new()
            .content(ItemsRepeater::new().virtual_source(source))
            .into()
    };

    Grid::new()
        .rows([GridLength::Auto, GridLength::Star(1.0)])
        .children((header.grid_row(0), Border::new().grid_row(1).content(body)))
        .into()
}

fn table_columns(show_pos: bool) -> [GridLength; 10] {
    [
        GridLength::Pixel(if show_pos { 38.0 } else { 0.0 }),
        GridLength::Pixel(26.0),
        GridLength::Star(2.6),
        GridLength::Star(1.6),
        GridLength::Pixel(62.0),
        GridLength::Pixel(46.0),
        GridLength::Pixel(52.0),
        GridLength::Pixel(92.0),
        GridLength::Pixel(52.0),
        GridLength::Star(1.4),
    ]
}

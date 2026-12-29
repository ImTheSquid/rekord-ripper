//! Native WinUI 3 `ContentDialog` modals for prompts, confirmations,
//! Search Syntax help, and Discovery dialogs.

use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::{ActiveDialog, AppState};
use crate::ui::{TEXT_MUTED, TONE_BAD, callout};

pub fn build_active_dialog(
    state: &AppState,
    sender: LocalSender<AppMessage>,
) -> Option<ContentDialog> {
    let dialog = state.active_dialog.as_ref()?;
    let s_close = sender.clone();

    let on_closed = move |res: ContentDialogResult| match res {
        ContentDialogResult::Primary => {
            let _ = s_close.send(AppMessage::DialogPrimary);
        }
        ContentDialogResult::Secondary => {
            let _ = s_close.send(AppMessage::DialogSecondary);
        }
        _ => {
            let _ = s_close.send(AppMessage::DialogClose);
        }
    };

    let cd = match dialog {
        ActiveDialog::NewPlaylist {
            parent_name, name, ..
        } => {
            let s_txt = sender.clone();
            let sub = parent_name
                .as_ref()
                .map(|p| format!("In \"{p}\""))
                .unwrap_or_else(|| "At top level".into());
            ContentDialog::new()
                .is_open(true)
                .title("New Playlist")
                .primary_button_text("Create")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new().text(sub).foreground(Brush::Solid(TEXT_MUTED)),
                            TextBox::new()
                                .placeholder_text("Playlist name")
                                .text(name.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::RenamePlaylist {
            original_name,
            name,
            is_folder,
            ..
        } => {
            let s_txt = sender.clone();
            let kind = if *is_folder { "Folder" } else { "Playlist" };
            ContentDialog::new()
                .is_open(true)
                .title(format!("Rename {kind}"))
                .primary_button_text("Rename")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(format!("Current name: \"{original_name}\""))
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text(format!("{kind} name"))
                                .text(name.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::DeletePlaylist { name, .. } => ContentDialog::new()
            .is_open(true)
            .title(format!("Delete \"{name}\"?"))
            .primary_button_text("Delete")
            .close_button_text("Cancel")
            .content(
                TextBlock::new()
                    .text("Tracks stay in your library.")
                    .text_wrapping(TextWrapping::Wrap),
            )
            .on_closed(on_closed),
        ActiveDialog::DefaultFilter { title, value, .. } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title(format!("Default Filter for {title}"))
                .primary_button_text("Save")
                .secondary_button_text("Apply to All")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text("Default search filter for this view. Leave empty to clear.")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("is:local -is:lossless")
                                .text(value.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::DeleteTracks {
            count,
            first_title,
            any_local_present,
            with_audio,
            ..
        } => {
            let title = if *count == 1 {
                format!("Delete \"{first_title}\" from the library?")
            } else {
                format!("Delete {count} tracks from the library?")
            };
            let s_chk = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title(title)
                .primary_button_text("Delete")
                .close_button_text("Cancel")
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(10.0)
                        .children((
                            TextBlock::new()
                                .text("Removes selected tracks from Rekordbox and its playlists. Shared audio files are kept.")
                                .text_wrapping(TextWrapping::Wrap),
                            CheckBox::new()
                                .content("Move local audio files to Recycle Bin")
                                .is_enabled(*any_local_present)
                                .is_checked(Some(*with_audio))
                                .on_is_checked_changed(move |v: Option<bool>| {
                                    let _ = s_chk.send(AppMessage::DialogBoolChanged(v.unwrap_or(false)));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::BypassRekordbox => ContentDialog::new()
            .is_open(true)
            .title("Write to master.db while Rekordbox is open?")
            .primary_button_text("Allow Writes")
            .close_button_text("Cancel")
            .content(callout(
                "Rekordbox may overwrite or corrupt changes while open. Resets on quit.",
                TONE_BAD,
            ))
            .on_closed(on_closed),
        ActiveDialog::SearchHelp => ContentDialog::new()
            .is_open(true)
            .title("Search Syntax")
            .close_button_text("Close")
            .content(
                TextBlock::new()
                    .text(
                        "burial untrue            both words\n\
                         \"burial untrue\"          exact phrase\n\
                         burial -remix            exclude term\n\
                         burial OR zomby          either term\n\
                         p:\"jack night\"           playlist or folder\n\
                         is:stream  is:missing    source or file status\n\
                         is:lossless  type:flac   format\n\
                         has:cues  is:locked      cues or lock status\n\
                         bpm:120-130  len:>6m     BPM or duration\n\n\
                         Terms match substrings. Numbers alone match a track ID.",
                    )
                    .text_wrapping(TextWrapping::Wrap)
                    .is_text_selection_enabled(true),
            )
            .on_closed(on_closed),
        ActiveDialog::Acknowledgments => {
            const NOTICES: &str = include_str!("../../../../THIRD_PARTY_NOTICES.md");
            ContentDialog::new()
                .is_open(true)
                .title("Acknowledgments")
                .close_button_text("Done")
                .content(
                    ScrollViewer::new()
                        .width(492.0)
                        .max_height(440.0)
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .content(
                            Border::new()
                                .width(476.0)
                                .padding(Thickness::new(0.0, 0.0, 14.0, 0.0))
                                .content(
                                    TextBlock::new()
                                        .text(NOTICES)
                                        .font_size(12.0)
                                        .text_wrapping(TextWrapping::Wrap)
                                        .is_text_selection_enabled(true),
                                ),
                        ),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::QuitWarning { detail } => ContentDialog::new()
            .is_open(true)
            .title("Quit Rekord Ripper?")
            .primary_button_text("Quit")
            .close_button_text("Cancel")
            .content(TextBlock::new().text(detail.as_str()).text_wrapping(TextWrapping::Wrap))
            .on_closed(on_closed),
        ActiveDialog::AddMusicLinks { text } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title("Add Music Links")
                .primary_button_text("Add Links")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text("Paste Bandcamp, SoundCloud, YouTube, Spotify, or track links (one per line):")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("https://artist.bandcamp.com/track/...")
                                .accepts_return(true)
                                .height(140.0)
                                .text(text.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::LiveModeConfirm => ContentDialog::new()
            .is_open(true)
            .title("Switch Discovery to Live Mode?")
            .primary_button_text("Switch to Live")
            .close_button_text("Cancel")
            .content(callout(
                "Live mode writes downloaded audio files into your Rekordbox library folder and modifies master.db.",
                TONE_BAD,
            ))
            .on_closed(on_closed),
        ActiveDialog::SetBandcampAmount { title, amount, .. } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title(format!("Bandcamp Amount — {title}"))
                .primary_button_text("Save")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text("Enter the amount to pay (e.g. 2.00) or leave blank for minimum price:")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("2.00")
                                .text(amount.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::MatchLocalTrack {
            title,
            query,
            selected_id,
            ..
        } => {
            let s_txt = sender.clone();
            let q = query.to_lowercase();
            let matches: Vec<View> = state
                .rows
                .iter()
                .filter(|r| q.is_empty() || r.row.search_blob.contains(&q))
                .take(15)
                .map(|r| {
                    let id = r.row.id.clone();
                    let sel = selected_id.as_deref() == Some(id.as_str());
                    let s_sel = sender.clone();
                    Border::new()
                        .padding(Thickness::xy(8.0, 4.0))
                        .corner_radius(4.0)
                        .background(if sel {
                            Brush::Solid(crate::ui::BG_SELECTION)
                        } else {
                            Brush::Solid(Color::argb(0, 0, 0, 0))
                        })
                        .on_pointer_pressed(move |p: PointerEventInfo| {
                            if p.is_left_button_pressed {
                                let _ = s_sel.send(AppMessage::DialogSelectOption(id.clone()));
                            }
                        })
                        .content(
                            TextBlock::new()
                                .text(format!(
                                    "{} — {}",
                                    crate::state::display_title(&r.row),
                                    r.row.artist
                                ))
                                .font_size(12.5),
                        )
                        .into()
                })
                .collect();
            ContentDialog::new()
                .is_open(true)
                .title(format!("Match Local Track — {title}"))
                .primary_button_text("Match Selected")
                .close_button_text("Cancel")
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBox::new()
                                .placeholder_text("Search your Rekordbox library…")
                                .text(query.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                            ScrollViewer::new().height(200.0).content(
                                StackPanel::new()
                                    .orientation(Orientation::Vertical)
                                    .spacing(2.0)
                                    .children(matches),
                            ),
                        )),
                )
                .on_closed(on_closed)
        }
    };

    Some(cd)
}

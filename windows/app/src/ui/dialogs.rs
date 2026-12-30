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
        ActiveDialog::About => {
            let icon = EncodedImage::new(
                include_bytes!("../../resources/AppIcon.png").to_vec(),
            );
            let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
            let link_btn = |label: &'static str, url: &'static str| -> View {
                Button::new()
                    .content(label)
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(move || {
                        let _ = crate::os_win::open_with_default_app(url);
                    })
                    .into()
            };
            ContentDialog::new()
                .is_open(true)
                .title("About Rekord Ripper")
                .primary_button_text("Acknowledgments…")
                .close_button_text("Close")
                .default_button(ContentDialogButton::Close)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .horizontal_alignment(HorizontalAlignment::Center)
                        .children((
                            Image::new()
                                .width(72.0)
                                .height(72.0)
                                .source_data(icon)
                                .stretch(Stretch::Uniform)
                                .horizontal_alignment(HorizontalAlignment::Center),
                            TextBlock::new()
                                .text("Rekord Ripper")
                                .font_size(20.0)
                                .horizontal_alignment(HorizontalAlignment::Center),
                            TextBlock::new()
                                .text(version)
                                .font_size(12.5)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .horizontal_alignment(HorizontalAlignment::Center),
                            TextBlock::new()
                                .text("Made by Alluja LLC")
                                .font_size(12.5)
                                .horizontal_alignment(HorizontalAlignment::Center),
                            Border::new()
                                .horizontal_alignment(HorizontalAlignment::Center)
                                .content(link_btn(
                                    "github.com/Alluja-LLC/rekord-ripper",
                                    "https://github.com/Alluja-LLC/rekord-ripper",
                                )),
                            TextBlock::new()
                                .text("Beat-grid analysis powered by PhaseIt (Apache-2.0).\n3-band waveform shading adapted from FizzyApple12/dj-tools (MIT).")
                                .font_size(11.5)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap)
                                .horizontal_alignment(HorizontalAlignment::Center),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(8.0)
                                .horizontal_alignment(HorizontalAlignment::Center)
                                .children((
                                    link_btn("PhaseIt", "https://github.com/Alluja-LLC/PhaseIt"),
                                    link_btn(
                                        "FizzyApple12/dj-tools",
                                        "https://github.com/FizzyApple12/dj-tools",
                                    ),
                                )),
                            TextBlock::new()
                                .text("© 2026 Alluja LLC")
                                .font_size(11.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .horizontal_alignment(HorizontalAlignment::Center),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::UpdateAvailable { version, notes } => {
            let mut items: Vec<View> = vec![
                TextBlock::new()
                    .text(format!(
                        "Rekord Ripper v{version} is ready to install (you currently have v{}).",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .font_size(13.0)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            ];
            if !notes.is_empty() {
                items.push(
                    TextBlock::new()
                        .text(notes.as_str())
                        .font_size(12.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                );
            }
            items.push(
                TextBlock::new()
                    .text("Rekord Ripper will download the update in the background and restart automatically.")
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            ContentDialog::new()
                .is_open(true)
                .title(format!("Update Available — v{version}"))
                .primary_button_text("Download & Restart")
                .secondary_button_text("View on GitHub")
                .close_button_text("Later")
                .default_button(ContentDialogButton::Primary)
                .content(
                    ScrollViewer::new()
                        .width(440.0)
                        .max_height(360.0)
                        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .spacing(8.0)
                                .children(items),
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
        ActiveDialog::EditDiscoveryTitle { title, .. } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title("Edit Search Title")
                .primary_button_text("Save")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text("Used when searching Bandcamp, Soulseek, and SoundCloud for offers:")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("Search title")
                                .text(title.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::SearchSoulseek { title, query, .. } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title("Alternate Soulseek Search")
                .primary_button_text("Search")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(format!("Search Soulseek (slskd) for “{title}” using an alternate query (results merge into this track's offers):"))
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("e.g. Artist Song Name")
                                .text(query.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::SetBandcampAmount { title, amount, .. } => {
            let s_txt = sender.clone();
            ContentDialog::new()
                .is_open(true)
                .title(format!("Set Bandcamp Amount — {title}"))
                .primary_button_text("Apply")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text("Amount in the listing currency (must be at least the listed minimum):")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            TextBox::new()
                                .placeholder_text("e.g. 2.00")
                                .text(amount.as_str())
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                                }),
                        )),
                )
                .on_closed(on_closed)
        }
        ActiveDialog::MatchLocalTrack {
            id,
            title,
            current_path,
            query,
            selected_path,
        } => {
            let s_txt = sender.clone();
            let items_arr: Vec<&serde_json::Value> = state
                .discovery
                .local_search
                .as_ref()
                .filter(|ls| ls.get("id").and_then(|v| v.as_i64()) == Some(*id))
                .and_then(|ls| ls.get("matches"))
                .and_then(|v| v.as_array())
                .map(|a| a.iter().collect())
                .unwrap_or_default();

            let matches: Vec<View> = if items_arr.is_empty() {
                vec![
                    TextBlock::new()
                        .text(if query.is_empty() {
                            "No local tracks found in your configured Rekordbox playlist or watched folders."
                        } else {
                            "No matching local tracks."
                        })
                        .font_size(12.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                ]
            } else {
                items_arr
                    .into_iter()
                    .take(40)
                    .map(|m| {
                        let path = m
                            .get("path")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned();
                        let label = m
                            .get("label")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&path);
                        let suggested = m
                            .get("suggested")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let file_name = std::path::Path::new(&path)
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or(&path);
                        let sel = selected_path.as_deref() == Some(path.as_str());
                        let s_sel = sender.clone();
                        let p_sel = path.clone();
                        Border::new()
                            .padding(Thickness::xy(8.0, 5.0))
                            .corner_radius(4.0)
                            .background(if sel {
                                Brush::Solid(crate::ui::BG_SELECTION)
                            } else {
                                Brush::Solid(Color::argb(0, 0, 0, 0))
                            })
                            .on_pointer_pressed(move |p: PointerEventInfo| {
                                if p.is_left_button_pressed {
                                    let _ = s_sel.send(AppMessage::DialogSelectOption(p_sel.clone()));
                                }
                            })
                            .content(
                                StackPanel::new()
                                    .orientation(Orientation::Vertical)
                                    .spacing(2.0)
                                    .children((
                                        TextBlock::new()
                                            .text(if suggested {
                                                format!("{label}  (Suggested)")
                                            } else {
                                                label.to_owned()
                                            })
                                            .font_size(12.5)
                                            .text_trimming(TextTrimming::CharacterEllipsis),
                                        TextBlock::new()
                                            .text(file_name)
                                            .font_size(11.0)
                                            .foreground(Brush::Solid(TEXT_MUTED))
                                            .text_trimming(TextTrimming::CharacterEllipsis),
                                    )),
                            )
                            .into()
                    })
                    .collect()
            };

            let s_pick = sender.clone();
            let chosen_note: Option<View> = selected_path
                .as_deref()
                .filter(|p| !p.is_empty())
                .map(|p| {
                    TextBlock::new()
                        .text(format!("Selected: {p}"))
                        .font_size(11.5)
                        .foreground(Brush::Solid(crate::ui::TONE_GOOD))
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .into()
                });
            let mut body_children: Vec<View> = vec![
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(6.0)
                    .children((
                        TextBox::new()
                            .placeholder_text("Search library or paste an audio file path…")
                            .text(query.as_str())
                            .grid_column(0)
                            .on_text_changed(move |t: std::rc::Rc<str>| {
                                let _ = s_txt.send(AppMessage::DialogTextChanged(t.to_string()));
                            }),
                        Button::new()
                            .content("Choose File…")
                            .grid_column(1)
                            .on_click(move || {
                                let _ = s_pick.send(AppMessage::DialogPickLocalFile);
                            }),
                    ))
                    .into(),
            ];
            if let Some(note) = chosen_note {
                body_children.push(note);
            }
            body_children.push(
                ScrollViewer::new()
                    .height(220.0)
                    .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(2.0)
                            .children(matches),
                    )
                    .into(),
            );

            let mut cd = ContentDialog::new()
                .is_open(true)
                .title(format!("Match Local Track — {title}"))
                .primary_button_text("Associate")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .width(492.0)
                        .children(body_children),
                )
                .on_closed(on_closed);
            if current_path.is_some() {
                cd = cd.secondary_button_text("Clear Match");
            }
            cd
        }
        ActiveDialog::DiscoveryCartReview => {
            let jobs: Vec<&serde_json::Value> = state
                .discovery
                .jobs
                .iter()
                .filter(|j| j.get("cart_item").is_some_and(|v| !v.is_null()))
                .collect();
            let rows: Vec<View> = if jobs.is_empty() {
                vec![
                    TextBlock::new()
                        .text("No approved Bandcamp releases are waiting to be added to cart.")
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                ]
            } else {
                jobs.iter()
                    .map(|j| {
                        let name = j.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let price = j.get("price").and_then(|v| v.as_str()).unwrap_or("");
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .column_spacing(8.0)
                            .children((
                                TextBlock::new()
                                    .text(name)
                                    .font_size(12.5)
                                    .text_wrapping(TextWrapping::Wrap)
                                    .grid_column(0),
                                TextBlock::new()
                                    .text(price)
                                    .font_size(12.5)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .grid_column(1),
                            ))
                            .into()
                    })
                    .collect()
            };
            ContentDialog::new()
                .is_open(true)
                .title("Add Approved Releases to Bandcamp")
                .primary_button_text("Add to Cart")
                .close_button_text("Cancel")
                .default_button(ContentDialogButton::Primary)
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(8.0)
                        .width(492.0)
                        .children((
                            TextBlock::new()
                                .text("Owned and in-cart items are skipped. Checkout stays on Bandcamp.")
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            ScrollViewer::new()
                                .max_height(240.0)
                                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                                .content(
                                    StackPanel::new()
                                        .orientation(Orientation::Vertical)
                                        .spacing(6.0)
                                        .children(rows),
                                ),
                        )),
                )
                .on_closed(on_closed)
        }
    };

    Some(cd)
}

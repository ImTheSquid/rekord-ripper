//! 6-tab Settings panel (`General`, `Analysis`, `Search`, `Sources`,
//! `Matching`, `Discovery`) with write-only credentials, PhaseIt ONNX model
//! download/reveal, Discovery folder configuration, and Chromium App-Bound
//! Encryption guidance.

use rekord_ripper::settings::Kind;
use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::AppState;
use crate::ui::{
    BG_ELEVATED, TEXT_MUTED, TONE_BAD, TONE_GOOD, TONE_WARN, callout, section_header,
};

const TABS: &[&str] = &[
    "General",
    "Analysis",
    "Search",
    "Sources",
    "Matching",
    "Discovery",
];

// WinUI 3 ContentDialog has a default MaxWidth of 548px (500px inner width after
// 24px left/right padding). Keep all dialog content strictly within 492px so
// text and right-aligned buttons never clip.
const DIALOG_CONTENT_WIDTH: f64 = 492.0;
const SCROLL_INNER_WIDTH: f64 = 474.0;

pub fn build_settings_dialog(state: &AppState, sender: LocalSender<AppMessage>) -> ContentDialog {
    let active_idx = state.settings_tab.min(TABS.len() - 1);
    let active_group = TABS[active_idx];

    let mut tab_buttons: Vec<View> = Vec::with_capacity(TABS.len());
    for (idx, label) in TABS.iter().enumerate() {
        let s_tab = sender.clone();
        let selected = idx == active_idx;
        tab_buttons.push(
            ToggleButton::new()
                .content(TextBlock::new().text(*label).font_size(12.0))
                .is_checked(Some(selected))
                .height(30.0)
                .on_is_checked_changed(move |_| {
                    let _ = s_tab.send(AppMessage::SetSettingsTab(idx));
                })
                .into(),
        );
    }

    let tab_bar = ScrollViewer::new()
        .width(DIALOG_CONTENT_WIDTH)
        .horizontal_scroll_bar_visibility(ScrollBarVisibility::Auto)
        .vertical_scroll_bar_visibility(ScrollBarVisibility::Disabled)
        .content(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(4.0)
                .children(tab_buttons),
        );

    let body = build_tab_body(state, active_group, sender.clone());

    let mut root_children: Vec<View> = Vec::new();
    if let Some(ref err) = state.setting_error
        && !err.is_empty()
    {
        root_children.push(callout(err, TONE_BAD));
    }
    root_children.push(tab_bar.into());
    root_children.push(
        ScrollViewer::new()
            .width(DIALOG_CONTENT_WIDTH)
            .max_height(430.0)
            .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
            .content(body)
            .into(),
    );

    let s_close = sender;
    ContentDialog::new()
        .is_open(true)
        .title("Settings")
        .close_button_text("Done")
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(10.0)
                .width(DIALOG_CONTENT_WIDTH)
                .children(root_children),
        )
        .on_closed(move |_| {
            let _ = s_close.send(AppMessage::OpenSettings);
        })
}

fn build_tab_body(state: &AppState, group: &str, sender: LocalSender<AppMessage>) -> View {
    let mut rows: Vec<View> = Vec::new();

    if group == "General" {
        let s_rep = sender.clone();
        let cur_lock = state.copy_lock;
        let s_lck = sender.clone();
        let cur_rep = state.copy_replace;
        let s_adv = sender.clone();

        rows.push(section_header("Copying Analysis"));
        rows.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(2.0)
                .children((
                    TextBlock::new()
                        .text("Replace existing cues")
                        .font_size(12.5)
                        .text_wrapping(TextWrapping::Wrap),
                    ToggleSwitch::new()
                        .is_on(state.copy_replace)
                        .on_toggled(move |on: bool| {
                            let _ = s_rep.send(AppMessage::SetCopyOpts {
                                replace: on,
                                lock: cur_lock,
                            });
                        }),
                ))
                .into(),
        );
        rows.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(2.0)
                .children((
                    TextBlock::new()
                        .text("Lock analysis after copying")
                        .font_size(12.5)
                        .text_wrapping(TextWrapping::Wrap),
                    ToggleSwitch::new()
                        .is_on(state.copy_lock)
                        .on_toggled(move |on: bool| {
                            let _ = s_lck.send(AppMessage::SetCopyOpts {
                                replace: cur_rep,
                                lock: on,
                            });
                        }),
                ))
                .into(),
        );
        rows.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(2.0)
                .children((
                    TextBlock::new()
                        .text("Auto-import and check downloads")
                        .font_size(12.5)
                        .text_wrapping(TextWrapping::Wrap),
                    ToggleSwitch::new()
                        .is_on(state.prefs.auto_advance)
                        .on_toggled(move |on: bool| {
                            let _ = s_adv.send(AppMessage::SetAutoAdvance(on));
                        }),
                ))
                .into(),
        );

        if let Some(ref cp) = state.config_path {
            let p_rev = cp.clone();
            let s_rev = sender.clone();
            rows.push(
                Border::new()
                    .padding(Thickness::uniform(10.0))
                    .corner_radius(6.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        Grid::new()
                            .columns([GridLength::Star(1.0), GridLength::Auto])
                            .column_spacing(8.0)
                            .children((
                                StackPanel::new()
                                    .orientation(Orientation::Vertical)
                                    .spacing(2.0)
                                    .grid_column(0)
                                    .children((
                                        TextBlock::new().text("Config file").font_size(12.5),
                                        TextBlock::new()
                                            .text(cp.display().to_string())
                                            .font_size(11.5)
                                            .foreground(Brush::Solid(TEXT_MUTED))
                                            .text_wrapping(TextWrapping::Wrap)
                                            .is_text_selection_enabled(true),
                                    )),
                                Button::new()
                                    .content("Reveal")
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(1)
                                    .on_click(move || {
                                        let _ = s_rev.send(AppMessage::RevealPath(p_rev.clone()));
                                    }),
                            )),
                    )
                    .into(),
            );
        }
        let s_auto_upd = sender.clone();
        rows.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(2.0)
                .children((
                    TextBlock::new()
                        .text("Automatically check for updates on launch")
                        .font_size(12.5)
                        .text_wrapping(TextWrapping::Wrap),
                    ToggleSwitch::new()
                        .is_on(state.prefs.auto_check_updates)
                        .on_toggled(move |on: bool| {
                            let _ = s_auto_upd.send(AppMessage::SetAutoCheckUpdates(on));
                        }),
                ))
                .into(),
        );
        let s_upd = sender.clone();
        rows.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    Button::new()
                        .content(if state.update_busy {
                            "Checking…"
                        } else {
                            "Check for Updates…"
                        })
                        .is_enabled(!state.update_busy)
                        .on_click(move || {
                            let _ = s_upd.send(AppMessage::CheckForUpdates);
                        }),
                    Button::new()
                        .content("GitHub Releases")
                        .on_click(|| {
                            let _ = crate::os_win::open_with_default_app(
                                crate::os_win::Updater::RELEASES_URL,
                            );
                        }),
                ))
                .into(),
        );
        if let Some(ref upd_msg) = state.update_status {
            rows.push(
                TextBlock::new()
                    .text(upd_msg.as_str())
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
    }

    if group == "Analysis"
        && let Some((ref status, avail, def_threads)) = state.phaseit_model
    {
        let s_dl = sender.clone();
        let s_rev = sender.clone();
        let path_rev = status.path.clone();
        let size_mb = status.size_bytes as f64 / (1024.0 * 1024.0);
        let status_txt = if status.cached {
            format!(
                "PhaseIt v{} cached ({:.1} MB) · CPU ONNX ({} cores available, default {} threads)",
                status.version, size_mb, avail, def_threads
            )
        } else {
            format!(
                "PhaseIt v{} not yet downloaded · CPU ONNX ({} cores available)",
                status.version, avail
            )
        };
        rows.push(
            Border::new()
                .padding(Thickness::uniform(10.0))
                .corner_radius(6.0)
                .background(Brush::Solid(BG_ELEVATED))
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(6.0)
                        .children((
                            section_header("PhaseIt ONNX Model"),
                            TextBlock::new()
                                .text(status_txt)
                                .font_size(12.0)
                                .foreground(Brush::Solid(if status.cached {
                                    TONE_GOOD
                                } else {
                                    TONE_WARN
                                }))
                                .text_wrapping(TextWrapping::Wrap),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .children((
                                    Button::new()
                                        .content(if status.cached {
                                            "Re-download Model"
                                        } else {
                                            "Download Model"
                                        })
                                        .on_click(move || {
                                            let _ = s_dl.send(AppMessage::DownloadPhaseItModel);
                                        }),
                                    Button::new()
                                        .content("Reveal Model Folder")
                                        .is_enabled(status.cached)
                                        .on_click(move || {
                                            let _ = s_rev.send(AppMessage::RevealPath(path_rev.clone()));
                                        }),
                                )),
                        )),
                )
                .into(),
        );
    }

    if group == "Sources" {
        rows.push(callout(
            "Windows note: Chrome/Edge v127+ uses App-Bound Encryption for browser cookies. Firefox profiles work directly, or export a cookies.txt file if Chromium cookie extraction is blocked.",
            TONE_WARN,
        ));
    }

    if group == "Discovery" {
        build_discovery_settings_rows(state, sender.clone(), &mut rows);
    } else {
        // Dynamic settings fields matching `Field.group`
        let mut last_group: Option<&str> = None;
        for (field, stored_value) in &state.settings {
            if !field_group_matches(field.group, group) {
                continue;
            }
            if last_group != Some(field.group) {
                rows.push(section_header(field.group));
                last_group = Some(field.group);
            }
            let value = state
                .setting_drafts
                .get(field.key)
                .unwrap_or(stored_value);
            let key = field.key.to_owned();
            let s = sender.clone();
            let control: View = match field.kind {
                Kind::Bool => {
                    let checked = value == "true";
                    ToggleSwitch::new()
                        .is_on(checked)
                        .on_toggled(move |on: bool| {
                            let _ = s.send(AppMessage::SetSetting {
                                key: key.clone(),
                                value: if on { "true".into() } else { "false".into() },
                            });
                        })
                        .into()
                }
                Kind::Choice(choices) => {
                    let list = choices();
                    let labels: Vec<String> = list.iter().map(|(_, lbl)| lbl.clone()).collect();
                    let values: Vec<String> = list.iter().map(|(val, _)| val.clone()).collect();
                    let sel_idx = values.iter().position(|v| v == value);
                    ComboBox::new()
                        .items_source(labels)
                        .selected_index(sel_idx)
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .on_selection_changed(move |idx: Option<usize>| {
                            if let Some(i) = idx
                                && let Some(v) = values.get(i)
                            {
                                let _ = s.send(AppMessage::SetSetting {
                                    key: key.clone(),
                                    value: v.clone(),
                                });
                            }
                        })
                        .into()
                }
                Kind::Path => {
                    let k_pick = key.clone();
                    let label_pick = field.label.to_owned();
                    let s_pick = sender.clone();
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(6.0)
                        .children((
                            TextBox::new()
                                .text(value.as_str())
                                .grid_column(0)
                                .on_text_changed(move |t: std::rc::Rc<str>| {
                                    let _ = s.send(AppMessage::SetSetting {
                                        key: key.clone(),
                                        value: t.to_string(),
                                    });
                                }),
                            Button::new()
                                .content("Browse…")
                                .grid_column(1)
                                .on_click(move || {
                                    let picked = match k_pick.as_str() {
                                        k if k.ends_with("_dir") => {
                                            crate::os_win::pick_folder(None, &label_pick)
                                        }
                                        "soundcloud.cookies_file" => crate::os_win::pick_file(
                                            None,
                                            &label_pick,
                                            &[
                                                ("Cookie Files", "*.txt"),
                                                ("All Files", "*.*"),
                                            ],
                                        ),
                                        "phaseit.model_path" => crate::os_win::pick_file(
                                            None,
                                            &label_pick,
                                            &[
                                                ("ONNX Models", "*.onnx"),
                                                ("All Files", "*.*"),
                                            ],
                                        ),
                                        "tools.ffmpeg_path"
                                        | "tools.ffprobe_path"
                                        | "soundcloud.yt_dlp_path" => crate::os_win::pick_file(
                                            None,
                                            &label_pick,
                                            &[
                                                ("Executables", "*.exe;*.cmd;*.bat"),
                                                ("All Files", "*.*"),
                                            ],
                                        ),
                                        _ => crate::os_win::pick_file(
                                            None,
                                            &label_pick,
                                            &[("All Files", "*.*")],
                                        ),
                                    };
                                    if let Ok(Some(path)) = picked {
                                        let _ = s_pick.send(AppMessage::SetSetting {
                                            key: k_pick.clone(),
                                            value: path.to_string_lossy().into_owned(),
                                        });
                                    }
                                }),
                        ))
                        .into()
                }
                _ => TextBox::new()
                    .text(value.as_str())
                    .on_text_changed(move |t: std::rc::Rc<str>| {
                        let _ = s.send(AppMessage::SetSetting {
                            key: key.clone(),
                            value: t.to_string(),
                        });
                    })
                    .into(),
            };

            let mut item_children: Vec<View> = vec![
                TextBlock::new()
                    .text(field.label)
                    .font_size(12.5)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
                control,
            ];
            if !field.help.is_empty() {
                item_children.push(
                    TextBlock::new()
                        .text(field.help)
                        .font_size(11.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap)
                        .into(),
                );
            }
            rows.push(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(3.0)
                    .children(item_children)
                    .into(),
            );
        }
    }

    // Write-only credentials on Sources tab
    if group == "Sources" && !state.credentials.is_empty() {
        rows.push(section_header("Credentials"));
        for (cred, cstate) in &state.credentials {
            let key = cred.key.to_owned();
            let s = sender.clone();
            let status_note = if cstate.overridden {
                "Overridden by environment / file".to_string()
            } else if cstate.set {
                "Saved (leave blank to keep, or enter new value)".to_string()
            } else {
                cstate.note.clone()
            };
            let input: View = if cred.secret {
                PasswordBox::new()
                    .placeholder_text(if cstate.set { "••••••••" } else { "Enter secret…" })
                    .on_password_changed(move |pw: std::rc::Rc<str>| {
                        let _ = s.send(AppMessage::SetCredential {
                            key: key.clone(),
                            value: pw.to_string(),
                        });
                    })
                    .into()
            } else {
                let draft_val = state
                    .credential_drafts
                    .get(cred.key)
                    .map(String::as_str)
                    .unwrap_or(cstate.value.as_str());
                TextBox::new()
                    .text(draft_val)
                    .on_text_changed(move |t: std::rc::Rc<str>| {
                        let _ = s.send(AppMessage::SetCredential {
                            key: key.clone(),
                            value: t.to_string(),
                        });
                    })
                    .into()
            };
            rows.push(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(2.0)
                    .children((
                        TextBlock::new()
                            .text(format!("{} · {}", cred.group, cred.label))
                            .font_size(12.5)
                            .text_wrapping(TextWrapping::Wrap),
                        input,
                        TextBlock::new()
                            .text(status_note)
                            .font_size(11.0)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap),
                    ))
                    .into(),
            );
        }
    }

    Border::new()
        .width(SCROLL_INNER_WIDTH)
        .padding(Thickness::new(2.0, 4.0, 14.0, 8.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(10.0)
                .children(rows),
        )
        .into()
}

fn build_discovery_settings_rows(
    state: &AppState,
    sender: LocalSender<AppMessage>,
    rows: &mut Vec<View>,
) {
    let locked = state.discovery.live;
    let draft = &state.discovery_settings_draft;

    if locked {
        let s_prev = sender.clone();
        rows.push(callout(
            "Settings are locked while Discovery is in Live mode. Return to Preview mode before editing Discovery folders.",
            TONE_WARN,
        ));
        rows.push(
            Button::new()
                .content("Return to Preview")
                .on_click(move || {
                    let _ = s_prev.send(AppMessage::DiscoveryToggleLive);
                })
                .into(),
        );
    }

    if !state.discovery.settings_error.is_empty() {
        rows.push(callout(&state.discovery.settings_error, TONE_BAD));
    }

    rows.push(section_header("SoundCloud"));
    rows.push(discovery_text_field(
        "Likes profile",
        "@handle",
        draft.soundcloud.as_deref().unwrap_or(""),
        "soundcloud",
        "",
        locked,
        sender.clone(),
    ));
    rows.push(discovery_text_field(
        "Playlist URL",
        "https://soundcloud.com/artist/sets/playlist",
        draft.soundcloud_playlist.as_deref().unwrap_or(""),
        "soundcloud_playlist",
        "Leave blank to use saved links only.",
        locked,
        sender.clone(),
    ));

    rows.push(section_header("Music URL Inbox"));
    rows.push(discovery_folder_field(
        "Music URL inbox",
        "Optional folder of .txt link lists",
        draft.link_inbox.as_deref().unwrap_or(""),
        "link_inbox",
        "Imports one URL per line from .txt files and moves them to Recycle Bin in Live mode.",
        locked,
        sender.clone(),
    ));

    rows.push(section_header("Folders"));
    rows.push(discovery_folder_field(
        "Browser downloads",
        "Downloads",
        &draft.downloads,
        "downloads",
        "Watched in Live mode for Bandcamp & manual browser downloads.",
        locked,
        sender.clone(),
    ));
    rows.push(discovery_folder_field(
        "Singles",
        "Documents\\dj",
        &draft.singles,
        "singles",
        "Destination for single tracks moved from Browser downloads or fetched by Discovery.",
        locked,
        sender.clone(),
    ));
    rows.push(discovery_folder_field(
        "Albums",
        "Documents\\albums",
        &draft.albums,
        "albums",
        "Destination for album folders unpacked or moved by Discovery.",
        locked,
        sender.clone(),
    ));

    rows.push(section_header("Rekordbox"));
    rows.push(discovery_text_field(
        "Playlist or prefix",
        "Collection only",
        draft.playlist_prefix.as_deref().unwrap_or("").trim(),
        "playlist_prefix",
        "Optional regular playlist or numbered series prefix, such as All or DJ/All. Rolls over to … 2 at 1,000 tracks.",
        locked,
        sender.clone(),
    ));

    let s_save = sender;
    rows.push(
        Button::new()
            .content(if state.discovery_settings_dirty {
                "Save Discovery Settings *"
            } else {
                "Save Discovery Settings"
            })
            .is_enabled(!locked)
            .on_click(move || {
                let _ = s_save.send(AppMessage::SaveDiscoverySettings);
            })
            .into(),
    );
}

fn discovery_text_field(
    label: &'static str,
    placeholder: &'static str,
    value: &str,
    field: &'static str,
    help: &'static str,
    locked: bool,
    sender: LocalSender<AppMessage>,
) -> View {
    let mut children: Vec<View> = vec![
        TextBlock::new()
            .text(label)
            .font_size(12.5)
            .text_wrapping(TextWrapping::Wrap)
            .into(),
        TextBox::new()
            .placeholder_text(placeholder)
            .text(value)
            .is_enabled(!locked)
            .on_text_changed(move |t: std::rc::Rc<str>| {
                let _ = sender.send(AppMessage::UpdateDiscoverySetting {
                    field,
                    value: t.to_string(),
                });
            })
            .into(),
    ];
    if !help.is_empty() {
        children.push(
            TextBlock::new()
                .text(help)
                .font_size(11.0)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    StackPanel::new()
        .orientation(Orientation::Vertical)
        .spacing(3.0)
        .children(children)
        .into()
}

fn discovery_folder_field(
    label: &'static str,
    placeholder: &'static str,
    value: &str,
    field: &'static str,
    help: &'static str,
    locked: bool,
    sender: LocalSender<AppMessage>,
) -> View {
    let s_txt = sender.clone();
    let s_pick = sender;
    let mut children: Vec<View> = vec![
        TextBlock::new()
            .text(label)
            .font_size(12.5)
            .text_wrapping(TextWrapping::Wrap)
            .into(),
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(6.0)
            .children((
                TextBox::new()
                    .placeholder_text(placeholder)
                    .text(value)
                    .is_enabled(!locked)
                    .grid_column(0)
                    .on_text_changed(move |t: std::rc::Rc<str>| {
                        let _ = s_txt.send(AppMessage::UpdateDiscoverySetting {
                            field,
                            value: t.to_string(),
                        });
                    }),
                Button::new()
                    .content("Browse…")
                    .is_enabled(!locked)
                    .grid_column(1)
                    .on_click(move || {
                        if let Ok(Some(folder)) = crate::os_win::pick_folder(None, label) {
                            let _ = s_pick.send(AppMessage::UpdateDiscoverySetting {
                                field,
                                value: folder.to_string_lossy().into_owned(),
                            });
                            // Auto-save folder picks immediately (1:1 parity with macOS).
                            let _ = s_pick.send(AppMessage::SaveDiscoverySettings);
                        }
                    }),
            ))
            .into(),
    ];
    if !help.is_empty() {
        children.push(
            TextBlock::new()
                .text(help)
                .font_size(11.0)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    StackPanel::new()
        .orientation(Orientation::Vertical)
        .spacing(3.0)
        .children(children)
        .into()
}

fn field_group_matches(field_group: &str, tab: &str) -> bool {
    let fg = field_group.to_lowercase();
    match tab {
        "General" => {
            fg.contains("general")
                || fg.contains("download")
                || fg.contains("library")
                || fg.contains("tools")
        }
        "Analysis" => fg.contains("phaseit") || fg.contains("analysis") || fg.contains("grid"),
        "Search" => fg.contains("search") || fg.contains("shop"),
        "Sources" => {
            fg.contains("source")
                || fg.contains("bandcamp")
                || fg.contains("soundcloud")
                || fg.contains("soulseek")
                || fg.contains("tidal")
                || fg.contains("qobuz")
                || fg.contains("browser")
        }
        "Matching" => fg.contains("match") || fg.contains("fingerprint"),
        _ => false,
    }
}

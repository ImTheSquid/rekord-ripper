//! 6-tab Settings panel (`General`, `Analysis`, `Search`, `Sources`,
//! `Matching`, `Discovery`) with write-only credentials, PhaseIt ONNX model
//! download/reveal, and Chromium App-Bound Encryption guidance.

use rekord_ripper::settings::Kind;
use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::AppState;
use crate::ui::{
    BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD, TONE_WARN, callout,
    section_header,
};

pub fn build_settings_dialog(state: &AppState, sender: LocalSender<AppMessage>) -> ContentDialog {
    let groups = [
        ("General", "General"),
        ("Analysis", "Analysis"),
        ("Search", "Search"),
        ("Sources", "Sources"),
        ("Matching", "Matching"),
        ("Discovery", "Discovery"),
    ];

    let mut tabs: Vec<PivotItem> = Vec::new();
    for (id, label) in groups {
        let content = build_tab_body(state, id, sender.clone());
        tabs.push(
            PivotItem::new()
                .header(label)
                .content(ScrollViewer::new().max_height(440.0).content(content)),
        );
    }

    let mut root_children: Vec<View> = Vec::new();
    if let Some(ref err) = state.setting_error
        && !err.is_empty()
    {
        root_children.push(callout(err, TONE_BAD));
    }
    root_children.push(Pivot::new().items(tabs).into());

    let s_close = sender;
    ContentDialog::new()
        .is_open(true)
        .title("Settings")
        .close_button_text("Done")
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(8.0)
                .min_width(620.0)
                .children(root_children),
        )
        .on_closed(move |_| {
            let _ = s_close.send(AppMessage::OpenSettings);
        })
}

fn build_tab_body(state: &AppState, group: &str, sender: LocalSender<AppMessage>) -> View {
    let mut rows: Vec<View> = Vec::new();

    if group == "General" {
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
                                    .grid_column(0)
                                    .children((
                                        TextBlock::new().text("Config file").font_size(12.5),
                                        TextBlock::new()
                                            .text(cp.display().to_string())
                                            .font_size(11.5)
                                            .foreground(Brush::Solid(TEXT_MUTED))
                                            .is_text_selection_enabled(true),
                                    )),
                                Button::new()
                                    .content("Reveal in Explorer")
                                    .grid_column(1)
                                    .on_click(move || {
                                        let _ = s_rev.send(AppMessage::RevealPath(p_rev.clone()));
                                    }),
                            )),
                    )
                    .into(),
            );
        }
        let s_upd = sender.clone();
        rows.push(
            Button::new()
                .content("Check for Updates…")
                .on_click(move || {
                    let _ = s_upd.send(AppMessage::CheckForUpdates);
                })
                .into(),
        );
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

    if group == "Discovery" && state.discovery.live {
        rows.push(callout(
            "Discovery is currently in Live mode. Switch to Preview mode before editing Discovery folders.",
            TONE_WARN,
        ));
    }

    // Dynamic settings fields matching `Field.group`
    let locked_discovery = group == "Discovery" && state.discovery.live;
    for (field, value) in &state.settings {
        let matches_group = field_group_matches(field.group, group);
        if !matches_group {
            continue;
        }
        let key = field.key.to_owned();
        let s = sender.clone();
        let control: View = match field.kind {
            Kind::Bool => {
                let checked = value == "true";
                ToggleSwitch::new()
                    .is_on(checked)
                    .is_enabled(!locked_discovery)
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
                    .is_enabled(!locked_discovery)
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
                            .is_enabled(!locked_discovery)
                            .grid_column(0)
                            .on_text_changed(move |t: std::rc::Rc<str>| {
                                let _ = s.send(AppMessage::SetSetting {
                                    key: key.clone(),
                                    value: t.to_string(),
                                });
                            }),
                        Button::new()
                            .content("Browse…")
                            .is_enabled(!locked_discovery)
                            .grid_column(1)
                            .on_click(move || {
                                if let Ok(Some(folder)) =
                                    crate::os_win::pick_folder(None, &label_pick)
                                {
                                    let _ = s_pick.send(AppMessage::SetSetting {
                                        key: k_pick.clone(),
                                        value: folder.to_string_lossy().into_owned(),
                                    });
                                }
                            }),
                    ))
                    .into()
            }
            _ => TextBox::new()
                .text(value.as_str())
                .is_enabled(!locked_discovery)
                .on_text_changed(move |t: std::rc::Rc<str>| {
                    let _ = s.send(AppMessage::SetSetting {
                        key: key.clone(),
                        value: t.to_string(),
                    });
                })
                .into(),
        };

        rows.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(3.0)
                .children((
                    TextBlock::new().text(field.label).font_size(12.5),
                    control,
                    TextBlock::new()
                        .text(field.help)
                        .font_size(11.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap),
                ))
                .into(),
        );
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
                TextBox::new()
                    .text(cstate.value.as_str())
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
                            .font_size(12.5),
                        input,
                        TextBlock::new()
                            .text(status_note)
                            .font_size(11.0)
                            .foreground(Brush::Solid(TEXT_MUTED)),
                    ))
                    .into(),
            );
        }
    }

    Border::new()
        .padding(Thickness::uniform(10.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(10.0)
                .children(rows),
        )
        .into()
}

fn field_group_matches(field_group: &str, tab: &str) -> bool {
    let fg = field_group.to_lowercase();
    match tab {
        "General" => fg.contains("general") || fg.contains("download") || fg.contains("library"),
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
        "Discovery" => fg.contains("discovery"),
        _ => false,
    }
}

#[allow(dead_code)]
fn _keep_tokens() {
    let _ = (BG_SURFACE, BORDER_SUBTLE);
}

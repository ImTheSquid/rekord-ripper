//! Full Discovery Workspace (`Wanted` / `Downloaded` / `Filed` / `Excluded`,
//! Preview/Live toggle, Actions menu, Job view, Acquisition Batch review with
//! Bandcamp price & USD FX totals, Cart Review, ZIP Archive cleanup, and Inspector).

use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::{AppState, DiscoveryTab};
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_ROW_ALT, BG_SELECTION, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED,
    TONE_BAD, TONE_GOOD, TONE_WARN, callout, pill, section_header,
};

pub fn build_discovery_view(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let d = &state.discovery;
    if !d.configured {
        let s_set = sender;
        return Border::new()
            .padding(Thickness::uniform(32.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(10.0)
                    .horizontal_alignment(HorizontalAlignment::Center)
                    .vertical_alignment(VerticalAlignment::Center)
                    .children((
                        TextBlock::new().text("Discovery Not Configured").font_size(18.0),
                        TextBlock::new()
                            .text("Configure your Discovery library and downloads folders in Settings → Discovery to track wanted releases, Bandcamp carts, and automatic filing.")
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap)
                            .max_width(440.0),
                        Button::new().content("Open Settings…").on_click(move || {
                            let _ = s_set.send(AppMessage::OpenSettings);
                        }),
                    )),
            )
            .into();
    }

    let mut top_items: Vec<View> = Vec::new();

    let count_group = |name: &str| -> usize {
        d.rows
            .iter()
            .filter(|r| {
                r.get("group")
                    .and_then(|v| v.as_str())
                    .is_some_and(|g| g.eq_ignore_ascii_case(name))
            })
            .count()
    };

    // Header bar: Tabs + Mode toggle + Sync + Actions
    let tab_btn = |tab: DiscoveryTab, label: String| {
        let active = state.discovery_tab == tab;
        let s = sender.clone();
        ToggleButton::new()
            .content(label)
            .is_checked(Some(active))
            .on_is_checked_changed(move |_| {
                let _ = s.send(AppMessage::DiscoveryTabSelected(tab));
            })
    };

    let s_live = sender.clone();
    let s_add = sender.clone();
    let s_sync = sender.clone();
    let s_act = sender.clone();

    let has_sc = d
        .settings
        .soundcloud
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || d.settings
            .soundcloud_playlist
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

    let actions_menu = Menu::new(
        [
            MenuItem::item("sync_recent", "Sync SoundCloud (Recent)"),
            MenuItem::item("sync_older", "Sync Older SoundCloud Likes"),
            MenuItem::item("sync_all", "Sync All SoundCloud Likes"),
            MenuItem::separator("d_s1"),
            MenuItem::item(
                "toggle_pause",
                if d.paused {
                    "Resume Discovery Downloads"
                } else {
                    "Pause Discovery Downloads"
                },
            ),
            MenuItem::separator("d_s2"),
            MenuItem::item("open_cart", "Open Bandcamp Cart in Browser"),
        ],
        move |k: Key| match k.as_str() {
            Some("sync_recent") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"action":"sync","older":false}"#.into(),
                ));
            }
            Some("sync_older") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"action":"sync","older":true}"#.into(),
                ));
            }
            Some("sync_all") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"action":"sync_all"}"#.into(),
                ));
            }
            Some("toggle_pause") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"action":"pause"}"#.into(),
                ));
            }
            Some("open_cart") => {
                let _ = crate::os_win::open_with_default_app("https://bandcamp.com/cart");
            }
            _ => {}
        },
    );

    let tab_label = |base: &str, n: usize| {
        if n > 0 {
            format!("{base} ({n})")
        } else {
            base.to_owned()
        }
    };

    let mut header_right: Vec<View> = Vec::new();
    if has_sc {
        header_right.push(
            Button::new()
                .content(if d.syncing { "Syncing…" } else { "Sync SoundCloud" })
                .is_enabled(!d.syncing)
                .on_click(move || {
                    let _ = s_sync.send(AppMessage::DiscoveryCommand(
                        r#"{"action":"sync","older":false}"#.into(),
                    ));
                })
                .into(),
        );
    }
    header_right.push(
        Button::new()
            .content("+ Add Links…")
            .on_click(move || {
                let _ = s_add.send(AppMessage::DiscoveryOpenAddLinks);
            })
            .into(),
    );
    header_right.push(DropDownButton::new().content("Actions").menu(actions_menu).into());
    header_right.push(
        ToggleButton::new()
            .content(if d.live { "● Live" } else { "Preview" })
            .is_checked(Some(d.live))
            .on_is_checked_changed(move |_| {
                let _ = s_live.send(AppMessage::DiscoveryToggleLive);
            })
            .into(),
    );

    top_items.push(
        Border::new()
            .padding(Thickness::xy(10.0, 8.0))
            .background(Brush::Solid(BG_SURFACE))
            .border_brush(Brush::Solid(BORDER_SUBTLE))
            .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
            .content(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .grid_column(0)
                            .children((
                                tab_btn(
                                    DiscoveryTab::Wanted,
                                    tab_label("Wanted", count_group("Wanted")),
                                ),
                                tab_btn(
                                    DiscoveryTab::Downloaded,
                                    tab_label("Downloaded", count_group("Downloaded")),
                                ),
                                tab_btn(
                                    DiscoveryTab::Filed,
                                    tab_label("Filed", count_group("Filed")),
                                ),
                                tab_btn(
                                    DiscoveryTab::Excluded,
                                    tab_label("Excluded", count_group("Excluded")),
                                ),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .grid_column(1)
                            .children(header_right),
                    )),
            )
            .into(),
    );

    // Live SoundCloud sync / metadata progress banner
    let loading_count = d.loading_row_count();
    if d.syncing || loading_count > 0 {
        let headline = if d.syncing {
            format!("Syncing {}…", d.sync_source_label())
        } else {
            format!(
                "Loading metadata for {} {}…",
                loading_count,
                if loading_count == 1 { "track" } else { "tracks" }
            )
        };
        let sub = if d.syncing && loading_count > 0 {
            format!(
                "Fetching SoundCloud feed via yt-dlp · loading metadata for {loading_count} track(s) · {} total in Discovery",
                d.rows.len()
            )
        } else if d.syncing {
            let mut parts = vec!["Fetching SoundCloud feed via yt-dlp (this can take a moment for large libraries)".to_owned()];
            if !d.rows.is_empty() {
                parts.push(format!("{} tracked so far", d.rows.len()));
            }
            parts.join(" · ")
        } else {
            format!("Resolving artist/title and matching against your library ({} total)", d.rows.len())
        };
        top_items.push(
            Border::new()
                .margin(Thickness::xy(10.0, 6.0))
                .padding(Thickness::uniform(10.0))
                .corner_radius(6.0)
                .background(Brush::Solid(BG_ELEVATED))
                .border_brush(Brush::Solid(ACCENT_BLUE))
                .border_thickness(Thickness::uniform(1.0))
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(4.0)
                        .children((
                            TextBlock::new().text(headline).font_size(13.0),
                            TextBlock::new()
                                .text(sub)
                                .font_size(11.5)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_wrapping(TextWrapping::Wrap),
                            ProgressBar::new().is_indeterminate(true),
                        )),
                )
                .into(),
        );
    }

    // Persistent status strip (last SoundCloud sync summary, downloads mode, library watch status)
    {
        let mut status_parts: Vec<String> = Vec::new();
        if !d.status.trim().is_empty() {
            status_parts.push(d.status.trim().to_owned());
        }
        if !d.downloads.trim().is_empty() {
            status_parts.push(d.downloads.trim().to_owned());
        }
        if !d.library_status.trim().is_empty() {
            status_parts.push(d.library_status.trim().to_owned());
        }
        if !status_parts.is_empty() {
            top_items.push(
                Border::new()
                    .padding(Thickness::xy(12.0, 5.0))
                    .background(Brush::Solid(BG_SURFACE))
                    .border_brush(Brush::Solid(BORDER_SUBTLE))
                    .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
                    .content(
                        TextBlock::new()
                            .text(status_parts.join("  ·  "))
                            .font_size(11.5)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap),
                    )
                    .into(),
            );
        }
    }

    if let Some(ref err) = d.error {
        top_items.push(callout(&err.message, TONE_BAD));
    }
    if let Some(ref le) = d.library_error
        && !le.is_empty()
    {
        top_items.push(callout(le, TONE_WARN));
    }

    // Active Discovery Job banner
    if let Some(ref job) = d.job {
        let title = job
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("Discovery job running…");
        let detail = job.get("detail").and_then(|v| v.as_str()).unwrap_or("");
        let s_cancel = sender.clone();
        top_items.push(
            Border::new()
                .margin(Thickness::xy(10.0, 4.0))
                .padding(Thickness::uniform(10.0))
                .corner_radius(6.0)
                .background(Brush::Solid(BG_ELEVATED))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .children((
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .spacing(4.0)
                                .grid_column(0)
                                .children((
                                    TextBlock::new().text(title).font_size(13.0),
                                    TextBlock::new()
                                        .text(detail)
                                        .font_size(11.5)
                                        .foreground(Brush::Solid(TEXT_MUTED)),
                                    ProgressBar::new().is_indeterminate(true),
                                )),
                            Button::new()
                                .content("Cancel")
                                .grid_column(1)
                                .on_click(move || {
                                    let _ = s_cancel.send(AppMessage::DiscoveryCommand(
                                        r#"{"cmd":"cancel_job"}"#.into(),
                                    ));
                                }),
                        )),
                )
                .into(),
        );
    }

    // Acquisition Batch Review card (when `plan` or `batch` is present)
    if let Some(ref batch) = d.plan.as_ref().or(d.batch.as_ref()) {
        top_items.push(build_batch_review_panel(batch, sender.clone()));
    }

    // Bandcamp Cart Review card (when `cart_review` is present)
    if let Some(ref cart) = d.cart_review {
        top_items.push(build_cart_review_panel(cart, sender.clone()));
    }

    // ZIP Archives cleanup strip (if archives need attention)
    if !d.archives.is_empty() {
        let mut a_rows: Vec<View> = vec![section_header(format!("ZIP Archives ({})", d.archives.len()))];
        for arch in d.archives.iter().take(6) {
            let path = arch
                .as_str()
                .or_else(|| arch.get("path").and_then(|v| v.as_str()))
                .or_else(|| arch.get("name").and_then(|v| v.as_str()))
                .unwrap_or("archive.zip")
                .to_owned();
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&path)
                .to_owned();
            let path_k = path.clone();
            let path_v = path.clone();
            let s_keep = sender.clone();
            let s_ver = sender.clone();
            a_rows.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        TextBlock::new()
                            .text(name)
                            .font_size(12.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .grid_column(1)
                            .children((
                                Button::new().content("Keep ZIP").on_click(move || {
                                    let _ = s_keep.send(AppMessage::DiscoveryCommand(
                                        serde_json::json!({"action":"review_archive","path":path_k,"keep":true}).to_string(),
                                    ));
                                }),
                                Button::new().content("Verify for Cleanup").on_click(move || {
                                    let _ = s_ver.send(AppMessage::DiscoveryCommand(
                                        serde_json::json!({"action":"review_archive","path":path_v,"keep":false})
                                            .to_string(),
                                    ));
                                }),
                            )),
                    ))
                    .into(),
            );
        }
        top_items.push(
            Border::new()
                .margin(Thickness::xy(10.0, 4.0))
                .padding(Thickness::uniform(10.0))
                .corner_radius(6.0)
                .background(Brush::Solid(BG_ELEVATED))
                .content(
                    StackPanel::new()
                        .orientation(Orientation::Vertical)
                        .spacing(6.0)
                        .children(a_rows),
                )
                .into(),
        );
    }

    // Rows list filtered by active tab (`group`) & search query
    let tab_group = match state.discovery_tab {
        DiscoveryTab::Wanted => "Wanted",
        DiscoveryTab::Downloaded => "Downloaded",
        DiscoveryTab::Filed => "Filed",
        DiscoveryTab::Excluded => "Excluded",
    };
    let q = state.discovery_query.to_lowercase();
    let mut list_rows: Vec<View> = Vec::new();
    for (idx, row) in d.rows.iter().enumerate() {
        let group = row
            .get("group")
            .and_then(|v| v.as_str())
            .or_else(|| row.get("status").and_then(|v| v.as_str()))
            .unwrap_or("");
        if !group.eq_ignore_ascii_case(tab_group) {
            continue;
        }
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or(group);
        let loading = row.get("loading").and_then(|v| v.as_bool()).unwrap_or(false);
        let title = row.get("title").and_then(|v| v.as_str()).unwrap_or("(untitled)");
        let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
        let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let key = row
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        if !q.is_empty()
            && !title.to_lowercase().contains(&q)
            && !detail.to_lowercase().contains(&q)
            && !source.to_lowercase().contains(&q)
        {
            continue;
        }
        let is_sel = state.discovery_selected_key.as_deref() == Some(key.as_str());
        let s_sel = sender.clone();
        let key_sel = key.clone();
        let pill_color = if loading {
            TONE_WARN
        } else if status.eq_ignore_ascii_case("Filed") || status.eq_ignore_ascii_case("Downloaded") {
            TONE_GOOD
        } else {
            ACCENT_BLUE
        };

        list_rows.push(
            Border::new()
                .padding(Thickness::xy(10.0, 6.0))
                .background(if is_sel {
                    Brush::Solid(BG_SELECTION)
                } else if idx % 2 == 1 {
                    Brush::Solid(BG_ROW_ALT)
                } else {
                    Brush::Solid(Color::argb(0, 0, 0, 0))
                })
                .on_pointer_pressed(move |p: PointerEventInfo| {
                    if p.is_left_button_pressed {
                        let _ = s_sel.send(AppMessage::DiscoverySelectRow(key_sel.clone()));
                    }
                })
                .content(
                    Grid::new()
                        .columns([
                            GridLength::Star(2.5),
                            GridLength::Star(1.6),
                            GridLength::Pixel(110.0),
                            GridLength::Pixel(108.0),
                        ])
                        .column_spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(title)
                                .font_size(13.0)
                                .foreground(if loading {
                                    Brush::Solid(TEXT_MUTED)
                                } else {
                                    Brush::Solid(Color::rgb(235, 240, 248))
                                })
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .grid_column(0),
                            TextBlock::new()
                                .text(detail)
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .grid_column(1),
                            TextBlock::new()
                                .text(source)
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .grid_column(2),
                            Border::new()
                                .grid_column(3)
                                .content(pill(
                                    if loading { format!("{status}…") } else { status.to_owned() },
                                    pill_color,
                                )),
                        )),
                )
                .into(),
        );
    }

    if list_rows.is_empty() {
        let empty_msg = if d.syncing {
            format!(
                "Syncing {}… tracks will appear here as soon as SoundCloud responds.",
                d.sync_source_label()
            )
        } else {
            format!("No {} tracks.", tab_group.to_lowercase())
        };
        list_rows.push(
            Border::new()
                .padding(Thickness::uniform(24.0))
                .content(
                    TextBlock::new()
                        .text(empty_msg)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .text_wrapping(TextWrapping::Wrap)
                        .horizontal_alignment(HorizontalAlignment::Center),
                )
                .into(),
        );
    }

    Grid::new()
        .rows([GridLength::Auto, GridLength::Star(1.0)])
        .children((
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .children(top_items)
                .grid_row(0),
            ScrollViewer::new().grid_row(1).content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .children(list_rows),
            ),
        ))
        .into()
}

fn build_batch_review_panel(batch: &serde_json::Value, sender: LocalSender<AppMessage>) -> View {
    let items = batch
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let total_usd = batch
        .get("total_usd")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut rows: Vec<View> = vec![
        section_header(format!(
            "Acquisition Batch Review ({} item(s){})",
            items.len(),
            if total_usd.is_empty() {
                String::new()
            } else {
                format!(" · Est. {total_usd}")
            }
        )),
    ];

    for item in items.iter().take(20) {
        let key = item
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("(untitled)")
            .to_owned();
        let source = item.get("choice").and_then(|v| v.as_str()).unwrap_or("Skip");
        let price = item
            .get("price")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let s_amt = sender.clone();
        let key_amt = key.clone();
        let title_amt = title.clone();
        let price_amt = price.clone();
        rows.push(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto, GridLength::Auto])
                .column_spacing(8.0)
                .children((
                    TextBlock::new()
                        .text(&title)
                        .font_size(12.5)
                        .text_trimming(TextTrimming::CharacterEllipsis)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    TextBlock::new()
                        .text(format!(
                            "{source}{}",
                            if price.is_empty() {
                                String::new()
                            } else {
                                format!(" · {price}")
                            }
                        ))
                        .font_size(12.0)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(1),
                    Button::new()
                        .content("Set Amount…")
                        .padding(Thickness::xy(6.0, 2.0))
                        .grid_column(2)
                        .on_click(move || {
                            let _ = s_amt.send(AppMessage::DiscoveryOpenBandcampAmount {
                                key: key_amt.clone(),
                                title: title_amt.clone(),
                                current: price_amt.clone(),
                            });
                        }),
                ))
                .into(),
        );
    }

    let s_app = sender.clone();
    let s_can = sender;
    rows.push(
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .children((
                Button::new().content("Approve & Run Batch").on_click(move || {
                    let _ = s_app.send(AppMessage::DiscoveryCommand(
                        r#"{"cmd":"approve_batch"}"#.into(),
                    ));
                }),
                Button::new().content("Cancel Batch").on_click(move || {
                    let _ = s_can.send(AppMessage::DiscoveryCommand(
                        r#"{"cmd":"cancel_batch"}"#.into(),
                    ));
                }),
            ))
            .into(),
    );

    Border::new()
        .margin(Thickness::xy(10.0, 6.0))
        .padding(Thickness::uniform(10.0))
        .corner_radius(6.0)
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(ACCENT_BLUE))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(rows),
        )
        .into()
}

fn build_cart_review_panel(cart: &serde_json::Value, sender: LocalSender<AppMessage>) -> View {
    let summary = cart
        .get("summary")
        .and_then(|v| v.as_str())
        .unwrap_or("Bandcamp cart ready to review.");
    let s_go = sender.clone();
    let s_can = sender;
    Border::new()
        .margin(Thickness::xy(10.0, 6.0))
        .padding(Thickness::uniform(10.0))
        .corner_radius(6.0)
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(TONE_GOOD))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children((
                    section_header("Bandcamp Cart Review"),
                    TextBlock::new()
                        .text(summary)
                        .font_size(12.5)
                        .text_wrapping(TextWrapping::Wrap),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(8.0)
                        .children((
                            Button::new().content("Add to Bandcamp Cart").on_click(move || {
                                let _ = s_go.send(AppMessage::DiscoveryCommand(
                                    r#"{"cmd":"confirm_cart"}"#.into(),
                                ));
                            }),
                            Button::new().content("Cancel").on_click(move || {
                                let _ = s_can.send(AppMessage::DiscoveryCommand(
                                    r#"{"cmd":"cancel_cart"}"#.into(),
                                ));
                            }),
                        )),
                )),
        )
        .into()
}

pub fn build_discovery_inspector(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let selected = state.discovery_selected_key.as_deref().and_then(|k| {
        state
            .discovery
            .rows
            .iter()
            .find(|r| r.get("key").and_then(|v| v.as_str()) == Some(k))
    });

    let inner: View = if let Some(row) = selected {
        let key = row
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let title = row
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("(untitled)")
            .to_owned();
        let group = row.get("group").and_then(|v| v.as_str()).unwrap_or("");
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
        let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let url = row.get("url").and_then(|v| v.as_str()).unwrap_or("").to_owned();

        let s_match = sender.clone();
        let s_exc = sender.clone();
        let s_want = sender.clone();
        let key_m = key.clone();
        let title_m = title.clone();
        let key_e = key.clone();
        let key_w = key.clone();

        let mut btns: Vec<View> = vec![
            Button::new()
                .content("Match Local Track…")
                .on_click(move || {
                    let _ = s_match.send(AppMessage::DiscoveryOpenMatchLocal {
                        key: key_m.clone(),
                        title: title_m.clone(),
                    });
                })
                .into(),
        ];
        if group.eq_ignore_ascii_case("Excluded") {
            btns.push(
                Button::new()
                    .content("Restore to Wanted")
                    .on_click(move || {
                        let _ = s_want.send(AppMessage::DiscoveryCommand(
                            serde_json::json!({"action":"exclude","key":key_w}).to_string(),
                        ));
                    })
                    .into(),
            );
        } else {
            btns.push(
                Button::new()
                    .content("Exclude")
                    .on_click(move || {
                        let _ = s_exc.send(AppMessage::DiscoveryCommand(
                            serde_json::json!({"action":"exclude","key":key_e}).to_string(),
                        ));
                    })
                    .into(),
            );
        }
        if !url.is_empty() {
            btns.push(
                Button::new()
                    .content("Open Link")
                    .on_click(move || {
                        let _ = crate::os_win::open_with_default_app(&url);
                    })
                    .into(),
            );
        }

        let mut insp_items: Vec<View> = vec![
            TextBlock::new()
                .text(&title)
                .font_size(15.0)
                .text_wrapping(TextWrapping::Wrap)
                .is_text_selection_enabled(true)
                .into(),
        ];
        if !source.is_empty() {
            insp_items.push(
                TextBlock::new()
                    .text(source)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .into(),
            );
        }
        if !detail.is_empty() {
            insp_items.push(
                TextBlock::new()
                    .text(detail)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        insp_items.push(pill(status, ACCENT_BLUE));
        insp_items.push(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(btns)
                .into(),
        );

        Border::new()
            .padding(Thickness::uniform(14.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(10.0)
                    .children(insp_items),
            )
            .into()
    } else {
        Border::new()
            .padding(Thickness::uniform(24.0))
            .content(
                TextBlock::new()
                    .text("Select a Discovery track")
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .horizontal_alignment(HorizontalAlignment::Center),
            )
            .into()
    };

    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(1.0, 0.0, 0.0, 0.0))
        .content(ScrollViewer::new().content(inner))
        .into()
}

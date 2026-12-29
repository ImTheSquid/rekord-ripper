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

    // Header bar: Tabs + Mode toggle + Actions
    let tab_btn = |tab: DiscoveryTab, label: &str| {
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
    let s_act = sender.clone();

    let actions_menu = Menu::new(
        [
            MenuItem::item("refresh", "Refresh Discovery"),
            MenuItem::item("sync_lib", "Sync Library Status"),
            MenuItem::separator("d_s1"),
            MenuItem::item("acquire", "Acquire Wanted Tracks…"),
            MenuItem::item("file_all", "File Downloaded Tracks"),
            MenuItem::item("scan_archives", "Scan ZIP Archives"),
            MenuItem::separator("d_s2"),
            MenuItem::item("open_cart", "Open Bandcamp Cart in Browser"),
        ],
        move |k: Key| match k.as_str() {
            Some("refresh") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(r#"{"cmd":"refresh"}"#.into()));
            }
            Some("sync_lib") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"cmd":"sync_library"}"#.into(),
                ));
            }
            Some("acquire") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(r#"{"cmd":"acquire"}"#.into()));
            }
            Some("file_all") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(r#"{"cmd":"file"}"#.into()));
            }
            Some("scan_archives") => {
                let _ = s_act.send(AppMessage::DiscoveryCommand(
                    r#"{"cmd":"scan_archives"}"#.into(),
                ));
            }
            Some("open_cart") => {
                let _ = crate::os_win::open_with_default_app("https://bandcamp.com/cart");
            }
            _ => {}
        },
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
                                tab_btn(DiscoveryTab::Wanted, "Wanted"),
                                tab_btn(DiscoveryTab::Downloaded, "Downloaded"),
                                tab_btn(DiscoveryTab::Filed, "Filed"),
                                tab_btn(DiscoveryTab::Excluded, "Excluded"),
                            )),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .grid_column(1)
                            .children((
                                Button::new().content("+ Add Music Links…").on_click(move || {
                                    let _ = s_add.send(AppMessage::DiscoveryOpenAddLinks);
                                }),
                                DropDownButton::new().content("Actions").menu(actions_menu),
                                ToggleButton::new()
                                    .content(if d.live { "● Live" } else { "Preview" })
                                    .is_checked(Some(d.live))
                                    .on_is_checked_changed(move |_| {
                                        let _ = s_live.send(AppMessage::DiscoveryToggleLive);
                                    }),
                            )),
                    )),
            )
            .into(),
    );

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

    // Acquisition Batch Review card (when `batch` is present)
    if let Some(ref batch) = d.batch {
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
            let name = arch.get("name").and_then(|v| v.as_str()).unwrap_or("archive.zip");
            let id = arch
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(name)
                .to_owned();
            let id_v = id.clone();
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
                                        serde_json::json!({"cmd":"keep_archive","id":id}).to_string(),
                                    ));
                                }),
                                Button::new().content("Verify for Cleanup").on_click(move || {
                                    let _ = s_ver.send(AppMessage::DiscoveryCommand(
                                        serde_json::json!({"cmd":"verify_archive","id":id_v})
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

    // Rows list filtered by active tab & search query
    let tab_str = match state.discovery_tab {
        DiscoveryTab::Wanted => "wanted",
        DiscoveryTab::Downloaded => "downloaded",
        DiscoveryTab::Filed => "filed",
        DiscoveryTab::Excluded => "excluded",
    };
    let q = state.discovery_query.to_lowercase();
    let mut list_rows: Vec<View> = Vec::new();
    for (idx, row) in d.rows.iter().enumerate() {
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if status != tab_str {
            continue;
        }
        let title = row.get("title").and_then(|v| v.as_str()).unwrap_or("(untitled)");
        let artist = row.get("artist").and_then(|v| v.as_str()).unwrap_or("");
        let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let key = row
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        if !q.is_empty()
            && !title.to_lowercase().contains(&q)
            && !artist.to_lowercase().contains(&q)
            && !source.to_lowercase().contains(&q)
        {
            continue;
        }
        let is_sel = state.discovery_selected_key.as_deref() == Some(key.as_str());
        let s_sel = sender.clone();
        let key_sel = key.clone();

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
                            GridLength::Pixel(96.0),
                        ])
                        .column_spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(title)
                                .font_size(13.0)
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .grid_column(0),
                            TextBlock::new()
                                .text(artist)
                                .font_size(12.5)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .text_trimming(TextTrimming::CharacterEllipsis)
                                .grid_column(1),
                            TextBlock::new()
                                .text(source)
                                .font_size(12.0)
                                .foreground(Brush::Solid(TEXT_MUTED))
                                .grid_column(2),
                            Border::new()
                                .grid_column(3)
                                .content(pill(status, ACCENT_BLUE)),
                        )),
                )
                .into(),
        );
    }

    if list_rows.is_empty() {
        list_rows.push(
            Border::new()
                .padding(Thickness::uniform(24.0))
                .content(
                    TextBlock::new()
                        .text(format!("No {tab_str} tracks."))
                        .foreground(Brush::Solid(TEXT_MUTED))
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
        let artist = row.get("artist").and_then(|v| v.as_str()).unwrap_or("");
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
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
        if status == "excluded" {
            btns.push(
                Button::new()
                    .content("Restore to Wanted")
                    .on_click(move || {
                        let _ = s_want.send(AppMessage::DiscoveryCommand(
                            serde_json::json!({"cmd":"restore","key":key_w}).to_string(),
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
                            serde_json::json!({"cmd":"exclude","key":key_e}).to_string(),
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

        Border::new()
            .padding(Thickness::uniform(14.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(10.0)
                    .children((
                        TextBlock::new()
                            .text(&title)
                            .font_size(15.0)
                            .text_wrapping(TextWrapping::Wrap)
                            .is_text_selection_enabled(true),
                        TextBlock::new()
                            .text(artist)
                            .font_size(12.5)
                            .foreground(Brush::Solid(TEXT_MUTED)),
                        pill(status, ACCENT_BLUE),
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(6.0)
                            .children(btns),
                    )),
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

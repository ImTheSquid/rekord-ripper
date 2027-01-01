//! Full Discovery Workspace (`Wanted` / `Downloaded` / `Filed` / `Excluded`,
//! Preview/Live toggle, Actions menu, live SoundCloud sync & metadata progress,
//! Acquisition Batch Review with per-item/batch source selection, Offers & Albums
//! inspection, Bandcamp price & USD FX totals, Cart Review, ZIP Archive cleanup,
//! active Acquisition Jobs, and full Discovery Inspector).
//!
//! 1:1 parity with `macos/app/Sources/RekordRipper/DiscoveryView.swift`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::{AppState, DiscoveryBatchSort, DiscoverySnapshot, DiscoverySort, DiscoveryTab};
use crate::ui::{
    ACCENT_BLUE, BG_ELEVATED, BG_ROW_ALT, BG_SELECTION, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED,
    TONE_BAD, TONE_GOOD, TONE_WARN, callout, pill, section_header,
};

fn row_group(row: &serde_json::Value) -> &str {
    row.get("group")
        .and_then(|v| v.as_str())
        .or_else(|| row.get("status").and_then(|v| v.as_str()))
        .unwrap_or("")
}

fn row_id(row: &serde_json::Value) -> Option<i64> {
    row.get("id").and_then(|v| v.as_i64())
}

fn wanted_request_ids(d: &DiscoverySnapshot) -> Vec<i64> {
    d.rows
        .iter()
        .filter(|r| row_group(r).eq_ignore_ascii_case("Wanted"))
        .filter_map(row_id)
        .collect()
}

fn cart_ready_jobs(d: &DiscoverySnapshot) -> Vec<&serde_json::Value> {
    d.jobs
        .iter()
        .filter(|j| j.get("cart_item").is_some_and(|v| !v.is_null()))
        .collect()
}

fn bandcamp_cart_configured(state: &AppState) -> bool {
    ["bandcamp.identity_cookie", "bandcamp.cart_client_id"]
        .iter()
        .all(|k| {
            state
                .credentials
                .iter()
                .any(|(c, st)| c.key == *k && st.set)
        })
}

fn jobs_state_map(d: &DiscoverySnapshot) -> HashMap<i64, String> {
    d.jobs
        .iter()
        .filter_map(|j| {
            let id = j.get("id").and_then(|v| v.as_i64())?;
            let st = j.get("state").and_then(|v| v.as_str())?;
            Some((id, st.to_owned()))
        })
        .collect()
}

/// Ordered list of visible Discovery rows for the active tab, search query,
/// and sort order. Shared by rendering, Shift-click range selection, Ctrl+A,
/// and post-removal selection advancement.
pub fn visible_discovery_rows(state: &AppState) -> Vec<&serde_json::Value> {
    let d = &state.discovery;
    let tab_group = match state.discovery_tab {
        DiscoveryTab::Wanted => "Wanted",
        DiscoveryTab::Downloaded => "Downloaded",
        DiscoveryTab::Filed => "Filed",
        DiscoveryTab::Excluded => "Excluded",
    };
    let q = state.discovery_query.trim().to_lowercase();
    let q_terms: Vec<&str> = q.split_whitespace().collect();
    let mut filtered_rows: Vec<(usize, &serde_json::Value)> = d
        .rows
        .iter()
        .enumerate()
        .filter(|(idx, row)| {
            let group = row_group(row);
            if !group.eq_ignore_ascii_case(tab_group) {
                return false;
            }
            if q_terms.is_empty() {
                return true;
            }
            if let Some(hay) = state.discovery_row_haystacks.get(*idx) {
                return q_terms.iter().all(|term| hay.contains(term));
            }
            let title = row.get("title").and_then(|v| v.as_str()).unwrap_or("");
            let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
            let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
            let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let hay = format!("{title} {detail} {source} {status}").to_lowercase();
            q_terms.iter().all(|term| hay.contains(term))
        })
        .collect();

    let jobs_by_id = jobs_state_map(d);
    match state.discovery_sort {
        DiscoverySort::Default => {}
        DiscoverySort::AwaitingSource => {
            filtered_rows.sort_by(|(ia, a), (ib, b)| {
                let rank = |row: &serde_json::Value| -> u8 {
                    let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    let job_state = row_id(row)
                        .and_then(|id| jobs_by_id.get(&id).map(String::as_str))
                        .unwrap_or("");
                    if matches!(
                        job_state,
                        "queued" | "running" | "browser" | "opened" | "covered" | "saved"
                    ) || matches!(status, "Queued" | "In Album")
                    {
                        2
                    } else if matches!(job_state, "review" | "failed")
                        || matches!(status, "Check" | "Wanted" | "Loading…" | "Review" | "Retry")
                    {
                        0
                    } else if matches!(status, "SC Free DL" | "Offer ↗" | "Soulseek" | "Artist ↗")
                        || job_state == "pick"
                    {
                        1
                    } else {
                        3
                    }
                };
                rank(a).cmp(&rank(b)).then_with(|| ia.cmp(ib))
            });
        }
        DiscoverySort::Title => {
            filtered_rows.sort_by(|(ia, a), (ib, b)| {
                let ta = a
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let tb = b
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                ta.cmp(&tb).then_with(|| ia.cmp(ib))
            });
        }
        DiscoverySort::Status => {
            filtered_rows.sort_by(|(ia, a), (ib, b)| {
                let sa = a
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                let sb = b
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                sa.cmp(&sb).then_with(|| ia.cmp(ib))
            });
        }
    }
    filtered_rows.into_iter().map(|(_, r)| r).collect()
}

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
                            .text("Configure your Discovery sources and folders in Settings → Discovery to track wanted releases, Bandcamp carts, and automatic filing.")
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap)
                            .max_width(440.0),
                        Button::new().content("Discovery Settings…").on_click(move || {
                            let _ = s_set.send(AppMessage::DiscoveryOpenSettings);
                        }),
                    )),
            )
            .into();
    }

    let mut top_items: Vec<View> = Vec::new();

    let count_group = |name: &str| -> usize {
        d.rows
            .iter()
            .filter(|r| row_group(r).eq_ignore_ascii_case(name))
            .count()
    };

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

    let has_sc_likes = d
        .settings
        .soundcloud
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_sc = has_sc_likes
        || d.settings
            .soundcloud_playlist
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    let all_wanted_ids = wanted_request_ids(d);
    let has_cart_items = !cart_ready_jobs(d).is_empty();

    let s_live = sender.clone();
    let s_sync = sender.clone();
    let s_rev_all = sender.clone();
    let s_act = sender.clone();
    let wanted_for_menu = all_wanted_ids.clone();
    let wanted_for_btn = all_wanted_ids.clone();

    let mut act_items: Vec<MenuItem> = Vec::new();
    if !all_wanted_ids.is_empty() {
        act_items.push(MenuItem::item(
            "review_all",
            format!("Review All Wanted ({})…", all_wanted_ids.len()),
        ));
        act_items.push(MenuItem::item("refresh_all_offers", "Refresh All Offers"));
    }
    act_items.push(MenuItem::item("add_links", "Add Music Links…"));
    if has_sc {
        act_items.push(MenuItem::item(
            "sync_recent",
            format!("Sync {}", d.sync_source_label()),
        ));
    } else {
        act_items.push(MenuItem::disabled("sync_recent", "Sync Sources"));
    }
    if has_sc_likes {
        act_items.push(MenuItem::item("sync_older", "Load Older SoundCloud Likes"));
        act_items.push(MenuItem::item(
            "sync_all",
            "Load All Public SoundCloud Likes",
        ));
    }
    act_items.push(if d.live {
        MenuItem::item("scan_downloads", "Scan Browser Downloads Now")
    } else {
        MenuItem::disabled("scan_downloads", "Scan Browser Downloads Now")
    });
    act_items.push(MenuItem::separator("d_s1"));
    let pause_lbl = if d.paused {
        "Resume Downloads"
    } else {
        "Pause Downloads"
    };
    act_items.push(if d.live {
        MenuItem::item("toggle_pause", pause_lbl)
    } else {
        MenuItem::disabled("toggle_pause", pause_lbl)
    });
    let cart_lbl = "Add Approved Releases to Cart…";
    act_items.push(if d.live && !d.cart_busy && has_cart_items {
        MenuItem::item("cart_review", cart_lbl)
    } else {
        MenuItem::disabled("cart_review", cart_lbl)
    });
    act_items.push(MenuItem::item("open_cart", "Open Bandcamp Cart"));
    act_items.push(MenuItem::separator("d_s2"));
    act_items.push(MenuItem::item("disc_settings", "Discovery Settings…"));

    let actions_menu = Menu::new(act_items, move |k: Key| match k.as_str() {
        Some("review_all") => {
            let _ = s_act.send(AppMessage::DiscoveryReviewBatch(wanted_for_menu.clone()));
        }
        Some("refresh_all_offers") => {
            let _ = s_act.send(AppMessage::DiscoveryCommand(
                r#"{"action":"refresh_all_offers"}"#.into(),
            ));
        }
        Some("add_links") => {
            let _ = s_act.send(AppMessage::DiscoveryOpenAddLinks);
        }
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
        Some("scan_downloads") => {
            let _ = s_act.send(AppMessage::DiscoveryCommand(
                r#"{"action":"scan_downloads"}"#.into(),
            ));
        }
        Some("toggle_pause") => {
            let _ = s_act.send(AppMessage::DiscoveryCommand(r#"{"action":"pause"}"#.into()));
        }
        Some("cart_review") => {
            let _ = s_act.send(AppMessage::DiscoveryOpenCartReview);
        }
        Some("open_cart") => {
            let _ = crate::os_win::open_with_default_app("https://bandcamp.com/cart");
        }
        Some("disc_settings") => {
            let _ = s_act.send(AppMessage::DiscoveryOpenSettings);
        }
        _ => {}
    });

    let tab_label = |base: &str, n: usize| {
        if n > 0 {
            format!("{base} ({n})")
        } else {
            base.to_owned()
        }
    };

    let mut header_right: Vec<View> = Vec::new();
    {
        let s_sort = sender.clone();
        let sort_menu = Menu::new(
            vec![
                MenuItem::item("default", "Default Order"),
                MenuItem::item("awaiting_source", "Awaiting Source First"),
                MenuItem::item("title", "Title (A–Z)"),
                MenuItem::item("status", "Status"),
            ],
            move |k: Key| {
                let next = match k.as_str() {
                    Some("awaiting_source") => DiscoverySort::AwaitingSource,
                    Some("title") => DiscoverySort::Title,
                    Some("status") => DiscoverySort::Status,
                    _ => DiscoverySort::Default,
                };
                let _ = s_sort.send(AppMessage::DiscoverySortChanged(next));
            },
        );
        header_right.push(
            Button::new()
                .content(format!("Sort: {} ▾", state.discovery_sort.label()))
                .menu(sort_menu)
                .into(),
        );
    }
    if state.discovery_tab == DiscoveryTab::Wanted && !wanted_for_btn.is_empty() {
        header_right.push(
            Button::new()
                .content("Review All…")
                .on_click(move || {
                    let _ =
                        s_rev_all.send(AppMessage::DiscoveryReviewBatch(wanted_for_btn.clone()));
                })
                .into(),
        );
    }
    if has_sc {
        header_right.push(
            Button::new()
                .content(if d.syncing { "Syncing…" } else { "Sync" })
                .is_enabled(!d.syncing)
                .on_click(move || {
                    let _ = s_sync.send(AppMessage::DiscoveryCommand(
                        r#"{"action":"sync","older":false}"#.into(),
                    ));
                })
                .tooltip(format!("Sync {}", d.sync_source_label()))
                .into(),
        );
    }
    header_right.push(Button::new().content("Actions ▾").menu(actions_menu).into());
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
                if loading_count == 1 {
                    "track"
                } else {
                    "tracks"
                }
            )
        };
        let sub = if d.syncing && loading_count > 0 {
            format!(
                "Fetching SoundCloud feed via yt-dlp · loading metadata for {loading_count} track(s) · {} total in Discovery",
                d.rows.len()
            )
        } else if d.syncing {
            let mut parts = vec![
                "Fetching SoundCloud feed via yt-dlp (this can take a moment for large libraries)"
                    .to_owned(),
            ];
            if !d.rows.is_empty() {
                parts.push(format!("{} tracked so far", d.rows.len()));
            }
            parts.join(" · ")
        } else {
            format!(
                "Resolving artist/title and matching against your library ({} total)",
                d.rows.len()
            )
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

    // Persistent status strip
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

    if let Some(err) = state.active_discovery_error() {
        let err_id = err.id;
        let s_dismiss = sender.clone();
        let mut actions: Vec<View> = Vec::new();
        if !d.live {
            let s_set = sender.clone();
            actions.push(
                Button::new()
                    .content("Discovery Settings…")
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(move || {
                        let _ = s_set.send(AppMessage::DiscoveryOpenSettings);
                    })
                    .into(),
            );
        }
        actions.push(
            Button::new()
                .content("✕")
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    let _ = s_dismiss.send(AppMessage::DismissDiscoveryError(err_id));
                })
                .tooltip("Dismiss")
                .into(),
        );
        top_items.push(
            Border::new()
                .padding(Thickness::xy(12.0, 8.0))
                .background(Brush::Solid(Color::argb(
                    36, TONE_BAD.r, TONE_BAD.g, TONE_BAD.b,
                )))
                .border_brush(Brush::Solid(Color::argb(
                    120, TONE_BAD.r, TONE_BAD.g, TONE_BAD.b,
                )))
                .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
                .content(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(8.0)
                        .children((
                            TextBlock::new()
                                .text(&err.message)
                                .font_size(12.5)
                                .foreground(Brush::Solid(TONE_BAD))
                                .text_wrapping(TextWrapping::Wrap)
                                .is_text_selection_enabled(true)
                                .vertical_alignment(VerticalAlignment::Center)
                                .grid_column(0),
                            StackPanel::new()
                                .orientation(Orientation::Horizontal)
                                .spacing(6.0)
                                .vertical_alignment(VerticalAlignment::Center)
                                .children(actions)
                                .grid_column(1),
                        )),
                )
                .into(),
        );
    }

    // When Acquisition Batch Review is open, show it full-width in the Discovery workspace!
    if state.discovery_batch_ids.is_some() {
        return Grid::new()
            .rows([GridLength::Auto, GridLength::Star(1.0)])
            .children((
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .children(top_items)
                    .grid_row(0),
                Border::new()
                    .grid_row(1)
                    .content(build_batch_review_workspace(state, sender)),
            ))
            .into();
    }

    // Rows list filtered by active tab (`group`), search query, and sort order
    let tab_group = match state.discovery_tab {
        DiscoveryTab::Wanted => "Wanted",
        DiscoveryTab::Downloaded => "Downloaded",
        DiscoveryTab::Filed => "Filed",
        DiscoveryTab::Excluded => "Excluded",
    };
    let filtered_rows = visible_discovery_rows(state);
    let jobs_by_id = jobs_state_map(d);

    let body: View = if filtered_rows.is_empty() {
        let empty_msg = if d.syncing {
            format!(
                "Syncing {}… tracks will appear here as soon as SoundCloud responds.",
                d.sync_source_label()
            )
        } else {
            format!("No {} tracks.", tab_group.to_lowercase())
        };
        Border::new()
            .padding(Thickness::uniform(24.0))
            .content(
                TextBlock::new()
                    .text(empty_msg)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .horizontal_alignment(HorizontalAlignment::Center),
            )
            .into()
    } else {
        let rows_rc: Rc<Vec<serde_json::Value>> =
            Rc::new(filtered_rows.into_iter().cloned().collect());
        let rows_for_key = Rc::clone(&rows_rc);
        let jobs_rc = Rc::new(jobs_by_id);
        let selected_keys: Rc<HashSet<String>> = Rc::new(state.discovery_selected_keys.clone());
        let selected_single: Rc<Option<String>> = Rc::new(state.discovery_selected_key.clone());
        let live = d.live;
        let searching_slsk = d.searching_soulseek_id;

        let mut hasher = DefaultHasher::new();
        state.discovery_rev.hash(&mut hasher);
        (state.discovery_tab as u8).hash(&mut hasher);
        (state.discovery_sort as u8).hash(&mut hasher);
        state.discovery_query.hash(&mut hasher);
        state.discovery_selected_key.hash(&mut hasher);
        searching_slsk.hash(&mut hasher);
        let mut sel_sorted: Vec<&str> = state
            .discovery_selected_keys
            .iter()
            .map(String::as_str)
            .collect();
        sel_sorted.sort_unstable();
        sel_sorted.hash(&mut hasher);
        let list_rev = hasher.finish();

        let source = VirtualSource::new(
            list_rev,
            rows_rc.len(),
            move |pos| {
                let key = rows_for_key[pos]
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if key.is_empty() {
                    Key::from(pos as u64)
                } else {
                    Key::from(key)
                }
            },
            move |pos| {
                let row = &rows_rc[pos];
                let group = row_group(row);
                let status = row.get("status").and_then(|v| v.as_str()).unwrap_or(group);
                let loading = row
                    .get("loading")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let title = row
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("(untitled)");
                let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                let source_txt = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
                let key = row
                    .get("key")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let is_sel = selected_keys.contains(&key)
                    || selected_single.as_deref() == Some(key.as_str());
                let s_sel = sender.clone();
                let key_sel = key.clone();
                let pill_color = if loading {
                    TONE_WARN
                } else if status.eq_ignore_ascii_case("Filed")
                    || status.eq_ignore_ascii_case("Downloaded")
                    || status == "SC Free DL"
                    || status == "In Album"
                {
                    TONE_GOOD
                } else {
                    ACCENT_BLUE
                };
                // Right-clicking any row in a multi-selection operates on the
                // entire selected batch (1:1 parity with macOS Table context menu).
                let target_rows: Vec<&serde_json::Value> =
                    if selected_keys.len() > 1 && selected_keys.contains(&key) {
                        rows_rc
                            .iter()
                            .filter(|r| {
                                r.get("key")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|k| selected_keys.contains(k))
                            })
                            .collect()
                    } else {
                        vec![row]
                    };
                let ctx_menu = build_rows_context_menu(
                    &target_rows,
                    live,
                    searching_slsk,
                    &jobs_rc,
                    true,
                    sender.clone(),
                );

                Border::new()
                    .height(34.0)
                    .padding(Thickness::xy(10.0, 4.0))
                    .background(if is_sel {
                        Brush::Solid(BG_SELECTION)
                    } else if pos % 2 == 1 {
                        Brush::Solid(BG_ROW_ALT)
                    } else {
                        Brush::Solid(Color::argb(0, 0, 0, 0))
                    })
                    .on_pointer_pressed(move |p: PointerEventInfo| {
                        if p.is_left_button_pressed {
                            let ctrl = p.modifiers.contains(InputModifiers::CONTROL);
                            let shift = p.modifiers.contains(InputModifiers::SHIFT);
                            let _ = s_sel.send(AppMessage::DiscoverySelectRow {
                                key: key_sel.clone(),
                                ctrl,
                                shift,
                            });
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
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(0),
                                TextBlock::new()
                                    .text(detail)
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .text_trimming(TextTrimming::CharacterEllipsis)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(1),
                                TextBlock::new()
                                    .text(source_txt)
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .text_trimming(TextTrimming::CharacterEllipsis)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(2),
                                Border::new()
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .grid_column(3)
                                    .content(pill(
                                        if loading {
                                            format!("{status}…")
                                        } else {
                                            status.to_owned()
                                        },
                                        pill_color,
                                    )),
                            )),
                    )
                    .menu(ctx_menu)
            },
        );

        ScrollViewer::new()
            .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
            .content(ItemsRepeater::new().virtual_source(source))
            .into()
    };

    Grid::new()
        .rows([GridLength::Auto, GridLength::Star(1.0)])
        .children((
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .children(top_items)
                .grid_row(0),
            Border::new().grid_row(1).content(body),
        ))
        .into()
}

/// Context / Review Actions menu for 1 or many selected Discovery rows
/// (1:1 port of macOS `DiscoveryReviewMenuContent`).
fn build_rows_context_menu(
    rows: &[&serde_json::Value],
    live: bool,
    searching_soulseek_id: Option<i64>,
    jobs_by_id: &HashMap<i64, String>,
    include_links: bool,
    sender: LocalSender<AppMessage>,
) -> Menu {
    let mut seen_ids = HashSet::new();
    let req_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| row_id(r))
        .filter(|id| seen_ids.insert(*id))
        .collect();
    let wanted_ids: Vec<i64> = {
        let mut seen = HashSet::new();
        rows.iter()
            .filter(|r| row_group(r).eq_ignore_ascii_case("Wanted"))
            .filter_map(|r| row_id(r))
            .filter(|id| seen.insert(*id))
            .collect()
    };

    let single_row = (rows.len() == 1).then(|| rows[0]);
    let single_id = single_row.and_then(row_id);
    let single_title = single_row
        .and_then(|r| r.get("title").and_then(|v| v.as_str()))
        .unwrap_or("(untitled)")
        .to_owned();
    let single_url = single_row
        .and_then(|r| r.get("url").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let single_path = single_row
        .and_then(|r| r.get("path").and_then(|v| v.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let accept_pairs: Vec<(i64, String, String)> = rows
        .iter()
        .filter_map(|r| {
            let id = row_id(r)?;
            let cp = r
                .get("candidate_path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())?
                .to_owned();
            let k = r.get("key").and_then(|v| v.as_str())?.to_owned();
            Some((id, cp, k))
        })
        .collect();

    let dismiss_keys: Vec<String> = rows
        .iter()
        .filter(|r| {
            r.get("has_match")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        })
        .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
        .collect();

    let pick_ids: Vec<i64> = {
        let mut seen = HashSet::new();
        rows.iter()
            .filter_map(|r| row_id(r))
            .filter(|id| jobs_by_id.get(id).map(String::as_str) == Some("pick"))
            .filter(|id| seen.insert(*id))
            .collect()
    };
    let non_pick_ids: Vec<i64> = {
        let mut seen = HashSet::new();
        rows.iter()
            .filter_map(|r| row_id(r))
            .filter(|id| {
                matches!(
                    jobs_by_id.get(id).map(String::as_str),
                    Some("skip" | "review" | "failed")
                )
            })
            .filter(|id| seen.insert(*id))
            .collect()
    };

    let filing_keys: Vec<String> = if live {
        rows.iter()
            .filter(|r| row_group(r).eq_ignore_ascii_case("Downloaded"))
            .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
            .collect()
    } else {
        Vec::new()
    };
    let single_retry_filing = filing_keys.len() == 1
        && single_row
            .and_then(|r| r.get("status").and_then(|v| v.as_str()))
            .is_some_and(|s| s.eq_ignore_ascii_case("Retry"));

    let all_keys: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
        .collect();
    let all_excluded = !rows.is_empty()
        && rows
            .iter()
            .all(|r| row_group(r).eq_ignore_ascii_case("Excluded"));

    let mut items: Vec<MenuItem> = Vec::new();
    if include_links {
        if !wanted_ids.is_empty() {
            items.push(MenuItem::item(
                "review",
                if wanted_ids.len() == 1 {
                    "Review Acquisition…".to_owned()
                } else {
                    format!("Review Selected Batch ({})…", wanted_ids.len())
                },
            ));
            items.push(MenuItem::separator("rc_s0"));
        }
        if single_url.is_some() {
            items.push(MenuItem::item("open_url", "Open Original"));
        }
        if single_path.is_some() {
            items.push(MenuItem::item("reveal", "Reveal File"));
        }
        if single_url.is_some() || single_path.is_some() {
            items.push(MenuItem::separator("rc_s1"));
        }
    }
    if !req_ids.is_empty() {
        items.push(MenuItem::item(
            "refresh_offers",
            if req_ids.len() == 1 {
                "Refresh Offers".to_owned()
            } else {
                format!("Refresh Offers ({})", req_ids.len())
            },
        ));
    }
    if single_id.is_some() {
        items.push(MenuItem::item("edit_title", "Edit Search Title…"));
        if searching_soulseek_id.is_none() {
            items.push(MenuItem::item("alt_soulseek", "Alternate Soulseek Search…"));
        } else {
            items.push(MenuItem::disabled(
                "alt_soulseek",
                "Alternate Soulseek Search…",
            ));
        }
        items.push(MenuItem::item("match_local", "Match Local File…"));
    }
    if !accept_pairs.is_empty() {
        items.push(MenuItem::item(
            "confirm_match",
            if accept_pairs.len() == 1 {
                "Confirm Match".to_owned()
            } else {
                format!("Confirm {} Matches", accept_pairs.len())
            },
        ));
    }
    if !dismiss_keys.is_empty() {
        items.push(MenuItem::item(
            "dismiss_match",
            if dismiss_keys.len() == 1 {
                "Dismiss Candidate".to_owned()
            } else {
                format!("Dismiss {} Candidates", dismiss_keys.len())
            },
        ));
    }
    if !pick_ids.is_empty() {
        items.push(MenuItem::item(
            "mark_manual",
            if pick_ids.len() == 1 {
                "Mark Manual Only".to_owned()
            } else {
                format!("Mark {} Manual Only", pick_ids.len())
            },
        ));
    }
    if !non_pick_ids.is_empty() {
        items.push(MenuItem::item(
            "include_batch",
            if non_pick_ids.len() == 1 {
                "Include in Batch".to_owned()
            } else {
                format!("Include {} in Batch", non_pick_ids.len())
            },
        ));
    }
    if !filing_keys.is_empty() {
        items.push(MenuItem::item(
            "approve_filing",
            if single_retry_filing {
                "Retry Filing".to_owned()
            } else if filing_keys.len() == 1 {
                "Approve Filing".to_owned()
            } else {
                format!("Approve Filing ({})", filing_keys.len())
            },
        ));
    }
    if !all_keys.is_empty() {
        if !items.is_empty() {
            items.push(MenuItem::separator("rc_s2"));
        }
        items.push(MenuItem::item(
            "toggle_exclude",
            if all_excluded {
                if all_keys.len() == 1 {
                    "Restore Discovery".to_owned()
                } else {
                    format!("Restore {} Items", all_keys.len())
                }
            } else if all_keys.len() == 1 {
                "Exclude".to_owned()
            } else {
                format!("Exclude {} Items", all_keys.len())
            },
        ));
    }

    Menu::new(items, move |k: Key| match k.as_str() {
        Some("review") => {
            if !wanted_ids.is_empty() {
                let _ = sender.send(AppMessage::DiscoveryReviewBatch(wanted_ids.clone()));
            }
        }
        Some("open_url") => {
            if let Some(ref u) = single_url {
                let _ = crate::os_win::open_with_default_app(u);
            }
        }
        Some("reveal") => {
            if let Some(ref p) = single_path {
                let _ = crate::os_win::reveal_in_explorer(std::path::Path::new(p));
            }
        }
        Some("refresh_offers") => {
            let cmds: Vec<String> = req_ids
                .iter()
                .map(|id| serde_json::json!({"action":"refresh_offers","id":id}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: Vec::new(),
            });
        }
        Some("edit_title") => {
            if let Some(id) = single_id {
                let _ = sender.send(AppMessage::DiscoveryOpenEditTitle {
                    id,
                    title: single_title.clone(),
                });
            }
        }
        Some("alt_soulseek") => {
            if let Some(id) = single_id {
                let _ = sender.send(AppMessage::DiscoveryOpenSoulseekSearch {
                    id,
                    title: single_title.clone(),
                });
            }
        }
        Some("match_local") => {
            if let Some(id) = single_id {
                let _ = sender.send(AppMessage::DiscoveryOpenMatchLocal {
                    id,
                    title: single_title.clone(),
                    current_path: single_path.clone(),
                });
            }
        }
        Some("confirm_match") => {
            let cmds: Vec<String> = accept_pairs
                .iter()
                .map(|(id, cp, _)| {
                    serde_json::json!({"action":"match","id":id,"path":cp}).to_string()
                })
                .collect();
            let remove_keys: Vec<String> = accept_pairs.iter().map(|(_, _, k)| k.clone()).collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands { cmds, remove_keys });
        }
        Some("dismiss_match") => {
            let cmds: Vec<String> = dismiss_keys
                .iter()
                .map(|key| serde_json::json!({"action":"dismiss_match","key":key}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: Vec::new(),
            });
        }
        Some("mark_manual") => {
            let cmds: Vec<String> = pick_ids
                .iter()
                .map(|id| serde_json::json!({"action":"manual","id":id}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: Vec::new(),
            });
        }
        Some("include_batch") => {
            let cmds: Vec<String> = non_pick_ids
                .iter()
                .map(|id| serde_json::json!({"action":"manual","id":id}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: Vec::new(),
            });
        }
        Some("approve_filing") => {
            let cmds: Vec<String> = filing_keys
                .iter()
                .map(|key| serde_json::json!({"action":"review_file","key":key}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: filing_keys.clone(),
            });
        }
        Some("toggle_exclude") => {
            let cmds: Vec<String> = all_keys
                .iter()
                .map(|key| serde_json::json!({"action":"exclude","key":key}).to_string())
                .collect();
            let _ = sender.send(AppMessage::DiscoveryBatchCommands {
                cmds,
                remove_keys: all_keys.clone(),
            });
        }
        _ => {}
    })
}

/// Full-width embedded Acquisition Batch Review workspace (1:1 port of macOS `DiscoveryBatch`).
fn build_batch_review_workspace(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let d = &state.discovery;
    let current_plan = d.plan.as_ref().filter(|p| {
        p.get("token").and_then(|v| v.as_str()) == Some(state.discovery_batch_token.as_str())
    });
    let plan = current_plan.or(state.discovery_batch_last_plan.as_ref());
    let updating = current_plan.is_none() && state.discovery_batch_last_plan.is_some();
    let review_err = d.review_error.as_ref().filter(|e| {
        e.get("token").and_then(|v| v.as_str()) == Some(state.discovery_batch_token.as_str())
    });

    // Header row: Title + Sort + Apply Source to Batch + Close
    let mut header_right: Vec<View> = Vec::new();
    {
        let s_bsort = sender.clone();
        let bsort_menu = Menu::new(
            vec![
                MenuItem::item("default", "Default Order"),
                MenuItem::item("awaiting_source", "Awaiting Source First"),
                MenuItem::item("source", "Source Type"),
                MenuItem::item("title", "Title (A–Z)"),
            ],
            move |k: Key| {
                let next = match k.as_str() {
                    Some("awaiting_source") => DiscoveryBatchSort::AwaitingSource,
                    Some("source") => DiscoveryBatchSort::Source,
                    Some("title") => DiscoveryBatchSort::Title,
                    _ => DiscoveryBatchSort::Default,
                };
                let _ = s_bsort.send(AppMessage::DiscoveryBatchSortChanged(next));
            },
        );
        header_right.push(
            Button::new()
                .content(format!("Sort: {} ▾", state.discovery_batch_sort.label()))
                .menu(bsort_menu)
                .into(),
        );
    }
    if let Some(p) = plan {
        let items = p
            .get("items")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let editable_items: Vec<&serde_json::Value> = items
            .iter()
            .filter(|i| i.get("editable").and_then(|v| v.as_bool()).unwrap_or(false))
            .collect();
        if editable_items.len() > 1 {
            let mut counts: BTreeMap<String, usize> = BTreeMap::new();
            for item in &editable_items {
                if let Some(srcs) = item.get("sources").and_then(|v| v.as_array()) {
                    for s in srcs.iter().filter_map(|v| v.as_str()) {
                        *counts.entry(s.to_owned()).or_insert(0) += 1;
                    }
                }
            }
            if !counts.is_empty() {
                let total_ed = editable_items.len();
                let menu_items: Vec<MenuItem> = counts
                    .iter()
                    .map(|(src, cnt)| {
                        MenuItem::item(src.as_str(), format!("{src} ({cnt} of {total_ed})"))
                    })
                    .collect();
                let s_batch = sender.clone();
                let batch_menu = Menu::new(menu_items, move |k: Key| {
                    if let Some(src) = k.as_str() {
                        let _ = s_batch.send(AppMessage::DiscoveryBatchEdit(serde_json::json!({
                            "kind": "source",
                            "source": src,
                        })));
                    }
                });
                header_right.push(
                    Button::new()
                        .content("Apply to Batch ▾")
                        .menu(batch_menu)
                        .into(),
                );
            }
        }
    }
    let s_close = sender.clone();
    header_right.push(
        Button::new()
            .content("Close Review")
            .on_click(move || {
                let _ = s_close.send(AppMessage::DiscoveryBatchClose);
            })
            .into(),
    );

    let header = Border::new()
        .padding(Thickness::xy(14.0, 10.0))
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(0.0, 0.0, 0.0, 1.0))
        .content(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .children((
                    TextBlock::new()
                        .text("Review Acquisition")
                        .font_size(16.0)
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(8.0)
                        .grid_column(1)
                        .children(header_right),
                )),
        );

    // Body: item list with per-item source picker & expandable Offers & Albums
    let body: View = if let Some(p) = plan {
        let items = p
            .get("items")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if items.is_empty() {
            Border::new()
                .padding(Thickness::uniform(24.0))
                .content(
                    TextBlock::new()
                        .text("No releases to review.")
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .horizontal_alignment(HorizontalAlignment::Center),
                )
                .into()
        } else {
            let mut ordered: Vec<(usize, &serde_json::Value)> = items.iter().enumerate().collect();
            match state.discovery_batch_sort {
                DiscoveryBatchSort::Default => {}
                DiscoveryBatchSort::AwaitingSource => {
                    ordered.sort_by(|(ia, a), (ib, b)| {
                        let tier = |item: &serde_json::Value| -> u8 {
                            let approved = item
                                .get("approved")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let covered = item
                                .get("covered")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let included = item
                                .get("included")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let has_sources = item
                                .get("sources")
                                .and_then(|v| v.as_array())
                                .is_some_and(|arr| !arr.is_empty());
                            if !approved && !covered && !included && has_sources {
                                0
                            } else if !approved && !covered && !included {
                                1
                            } else if included && !approved {
                                2
                            } else if covered {
                                3
                            } else {
                                4
                            }
                        };
                        tier(a).cmp(&tier(b)).then_with(|| ia.cmp(ib))
                    });
                }
                DiscoveryBatchSort::Source => {
                    ordered.sort_by(|(ia, a), (ib, b)| {
                        let key = |item: &serde_json::Value| -> (u8, String, String) {
                            let approved = item
                                .get("approved")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let covered = item
                                .get("covered")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let included = item
                                .get("included")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let provider = item
                                .get("provider")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            let first_src = item
                                .get("sources")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| arr.first())
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            let title = item
                                .get("title")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_lowercase();
                            if (included || approved || covered)
                                && let Some(p) = provider
                            {
                                (0, p.to_lowercase(), title)
                            } else if let Some(s) = first_src {
                                (1, s.to_lowercase(), title)
                            } else {
                                (2, String::new(), title)
                            }
                        };
                        key(a).cmp(&key(b)).then_with(|| ia.cmp(ib))
                    });
                }
                DiscoveryBatchSort::Title => {
                    ordered.sort_by(|(ia, a), (ib, b)| {
                        let ta = a
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        let tb = b
                            .get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_lowercase();
                        ta.cmp(&tb).then_with(|| ia.cmp(ib))
                    });
                }
            }
            let items_rc: Rc<Vec<serde_json::Value>> =
                Rc::new(ordered.into_iter().map(|(_, item)| item.clone()).collect());
            let items_for_key = Rc::clone(&items_rc);
            let ctx = BatchRowContext {
                cart_busy: d.cart_busy,
                expanded_id: state.discovery_batch_expanded_id,
                searching_soulseek_id: d.searching_soulseek_id,
                inspected: d.inspected,
                offers: Rc::new(d.offers.clone()),
            };
            let mut hasher = DefaultHasher::new();
            state.discovery_rev.hash(&mut hasher);
            (state.discovery_batch_sort as u8).hash(&mut hasher);
            state.discovery_batch_expanded_id.hash(&mut hasher);
            d.inspected.hash(&mut hasher);
            d.searching_soulseek_id.hash(&mut hasher);
            d.cart_busy.hash(&mut hasher);
            state.discovery_batch_token.hash(&mut hasher);
            let batch_rev = hasher.finish();
            let s_row = sender.clone();

            let source = VirtualSource::new(
                batch_rev,
                items_rc.len(),
                move |pos| {
                    let id = items_for_key[pos]
                        .get("id")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(pos as i64);
                    Key::from(id as u64)
                },
                move |pos| {
                    Border::new()
                        .margin(Thickness::new(14.0, 4.0, 18.0, 4.0))
                        .content(build_batch_item_row(&ctx, &items_rc[pos], s_row.clone()))
                },
            );

            ScrollViewer::new()
                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                .content(ItemsRepeater::new().virtual_source(source))
                .into()
        }
    } else if let Some(err) = review_err {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("Review failed.");
        let s_retry = sender.clone();
        Border::new()
            .padding(Thickness::uniform(20.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(10.0)
                    .children((
                        callout(msg, TONE_BAD),
                        Button::new().content("Refresh Batch").on_click(move || {
                            let _ = s_retry.send(AppMessage::DiscoveryBatchRefresh);
                        }),
                    )),
            )
            .into()
    } else {
        Border::new()
            .padding(Thickness::uniform(24.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text("Updating offers and Bandcamp prices…")
                            .foreground(Brush::Solid(TEXT_MUTED)),
                        ProgressBar::new().is_indeterminate(true),
                    )),
            )
            .into()
    };

    // Footer: summary, USD total, preview notice, Approve / Add to Cart button
    let mut footer_items: Vec<View> = Vec::new();
    if let Some(p) = plan {
        let price_error = p
            .get("price_error")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let summary = p.get("summary").and_then(|v| v.as_str()).unwrap_or("");
        let total = p.get("total").and_then(|v| v.as_str()).unwrap_or("");
        let ready = p.get("ready").and_then(|v| v.as_bool()).unwrap_or(false);
        let cart_count = p.get("cart_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let approval_count = p
            .get("approval_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);

        if price_error {
            let err_msg = p
                .get("price_error_detail")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Bandcamp price check failed.");
            let s_retry = sender.clone();
            footer_items.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .column_spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text(err_msg)
                            .foreground(Brush::Solid(TONE_WARN))
                            .text_wrapping(TextWrapping::Wrap)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        Button::new()
                            .content("Retry")
                            .grid_column(1)
                            .on_click(move || {
                                let _ = s_retry.send(AppMessage::DiscoveryBatchRefresh);
                            }),
                    ))
                    .into(),
            );
        } else {
            footer_items.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        TextBlock::new()
                            .text(summary)
                            .font_size(12.5)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        TextBlock::new()
                            .text(total)
                            .font_size(14.0)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(1),
                    ))
                    .into(),
            );
        }

        let adds_to_cart = cart_count > 0;
        let cart_only = adds_to_cart && approval_count == 0;
        let bc_ready = bandcamp_cart_configured(state);
        let action_btn: View = if adds_to_cart && !bc_ready {
            let s_set = sender.clone();
            Button::new()
                .content("Set Up Bandcamp Cart…")
                .on_click(move || {
                    let _ = s_set.send(AppMessage::OpenSettings);
                })
                .into()
        } else {
            let lbl = if cart_only {
                "Add to Cart"
            } else if adds_to_cart {
                "Approve & Add to Cart"
            } else {
                "Approve"
            };
            let enabled = !updating && d.live && ready && !(adds_to_cart && d.cart_busy);
            let s_app = sender.clone();
            Button::new()
                .content(lbl)
                .is_enabled(enabled)
                .on_click(move || {
                    let _ = s_app.send(AppMessage::DiscoveryBatchApprove);
                })
                .into()
        };

        let left_note = if updating {
            "Updating selection…"
        } else if !d.live {
            "Preview mode · switch to Live to approve downloads or add to cart"
        } else if adds_to_cart && d.cart_busy {
            "Bandcamp cart update in progress…"
        } else {
            ""
        };
        footer_items.push(
            Grid::new()
                .columns([GridLength::Star(1.0), GridLength::Auto])
                .children((
                    TextBlock::new()
                        .text(left_note)
                        .font_size(11.5)
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .vertical_alignment(VerticalAlignment::Center)
                        .grid_column(0),
                    Border::new().grid_column(1).content(action_btn),
                ))
                .into(),
        );
    }

    let footer = Border::new()
        .padding(Thickness::xy(14.0, 10.0))
        .background(Brush::Solid(BG_ELEVATED))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(0.0, 1.0, 0.0, 0.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(8.0)
                .children(footer_items),
        );

    Grid::new()
        .rows([GridLength::Auto, GridLength::Star(1.0), GridLength::Auto])
        .children((
            header.grid_row(0),
            Border::new().grid_row(1).content(body),
            footer.grid_row(2),
        ))
        .into()
}

struct BatchRowContext {
    cart_busy: bool,
    expanded_id: Option<i64>,
    searching_soulseek_id: Option<i64>,
    inspected: Option<i64>,
    offers: Rc<Vec<serde_json::Value>>,
}

fn build_batch_item_row(
    ctx: &BatchRowContext,
    item: &serde_json::Value,
    sender: LocalSender<AppMessage>,
) -> View {
    let id = item.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let title = item
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("(untitled)")
        .to_owned();
    let provider = item.get("provider").and_then(|v| v.as_str());
    let offer = item.get("offer").and_then(|v| v.as_str());
    let price = item.get("price").and_then(|v| v.as_str()).unwrap_or("");
    let covered = item
        .get("covered")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let included = item
        .get("included")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let approved = item
        .get("approved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let editable = item
        .get("editable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let page = item.get("page").and_then(|v| v.as_str()).map(str::to_owned);
    let open_url = item
        .get("open_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let sc_cookies_hint = item
        .get("sc_cookies_hint")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let offer_warning = item
        .get("offer_warning")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let sources: Vec<String> = item
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    let mut left_col: Vec<View> = vec![
        TextBlock::new()
            .text(&title)
            .font_size(13.0)
            .text_wrapping(TextWrapping::Wrap)
            .into(),
    ];
    if let Some(off) = offer {
        left_col.push(
            TextBlock::new()
                .text(off)
                .font_size(11.5)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    if approved {
        let mut st_row: Vec<View> = vec![pill("Approved", TONE_GOOD)];
        if let Some(ref url) = page {
            let u = url.clone();
            st_row.push(
                Button::new()
                    .content("Open Release")
                    .padding(Thickness::xy(6.0, 2.0))
                    .on_click(move || {
                        let _ = crate::os_win::open_with_default_app(&u);
                    })
                    .into(),
            );
        }
        left_col.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children(st_row)
                .into(),
        );
    } else if covered {
        left_col.push(pill("Covered by album", TONE_GOOD));
    } else if !included {
        left_col.push(
            TextBlock::new()
                .text(if sources.is_empty() {
                    "No offers · not included"
                } else {
                    "Choose a source to include"
                })
                .font_size(11.5)
                .foreground(Brush::Solid(TONE_WARN))
                .into(),
        );
    }
    if sc_cookies_hint {
        left_col.push(
            TextBlock::new()
                .text("Tip: set SoundCloud cookies in Settings to auto-download originals, or open the page in your browser.")
                .font_size(11.0)
                .foreground(Brush::Solid(TONE_WARN))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    if let Some(warn) = offer_warning {
        left_col.push(
            TextBlock::new()
                .text(warn)
                .font_size(11.0)
                .foreground(Brush::Solid(TONE_WARN))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }

    let mut right_col: Vec<View> = Vec::new();
    if !price.is_empty() {
        right_col.push(
            TextBlock::new()
                .text(price)
                .font_size(12.5)
                .vertical_alignment(VerticalAlignment::Center)
                .into(),
        );
    }
    if editable {
        let src_title = if sources.is_empty() {
            "No offers".to_owned()
        } else if approved || included || covered {
            format!("{} ▾", provider.unwrap_or("Selected"))
        } else {
            "Choose Source ▾".to_owned()
        };
        let menu_items: Vec<MenuItem> = sources
            .iter()
            .map(|s| MenuItem::item(s.as_str(), s.as_str()))
            .collect();
        let s_src = sender.clone();
        let src_menu = Menu::new(menu_items, move |k: Key| {
            if let Some(src) = k.as_str() {
                let _ = s_src.send(AppMessage::DiscoveryBatchEdit(serde_json::json!({
                    "kind": "source",
                    "source": src,
                    "target": id,
                })));
            }
        });
        right_col.push(
            Button::new()
                .content(src_title)
                .is_enabled(!sources.is_empty() && !(approved && ctx.cart_busy))
                .menu(src_menu)
                .into(),
        );
    }

    let mut card_children: Vec<View> = vec![
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .column_spacing(10.0)
            .children((
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(3.0)
                    .grid_column(0)
                    .children(left_col),
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1)
                    .children(right_col),
            ))
            .into(),
    ];

    if editable {
        let expanded = ctx.expanded_id == Some(id);
        let searching_slsk = ctx.searching_soulseek_id == Some(id);
        let s_exp = sender.clone();
        let s_slsk = sender.clone();
        let t_slsk = title.clone();
        let mut toggle_row: Vec<View> = vec![
            Button::new()
                .content(if expanded {
                    "▾ Offers and Albums"
                } else {
                    "▸ Offers and Albums"
                })
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    let _ = s_exp.send(AppMessage::DiscoveryBatchToggleOffers(id));
                })
                .into(),
            Button::new()
                .content(if searching_slsk {
                    "Searching Soulseek…"
                } else {
                    "Alternate Soulseek…"
                })
                .is_enabled(ctx.searching_soulseek_id.is_none())
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    let _ = s_slsk.send(AppMessage::DiscoveryOpenSoulseekSearch {
                        id,
                        title: t_slsk.clone(),
                    });
                })
                .into(),
        ];
        if !approved
            && sc_cookies_hint
            && let Some(ref url) = open_url
        {
            let u = url.clone();
            toggle_row.push(
                Button::new()
                    .content("Open Page")
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(move || {
                        let _ = crate::os_win::open_with_default_app(&u);
                    })
                    .into(),
            );
        }
        if sc_cookies_hint {
            let s_set = sender.clone();
            toggle_row.push(
                Button::new()
                    .content("SoundCloud Settings…")
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(move || {
                        let _ = s_set.send(AppMessage::OpenSettings);
                    })
                    .into(),
            );
        }
        if (included || approved) && provider == Some("Bandcamp") {
            let s_amt = sender.clone();
            let t_amt = title.clone();
            toggle_row.push(
                Button::new()
                    .content("Set Bandcamp Amount…")
                    .padding(Thickness::xy(8.0, 3.0))
                    .on_click(move || {
                        let _ = s_amt.send(AppMessage::DiscoveryOpenBandcampAmount {
                            id,
                            title: t_amt.clone(),
                        });
                    })
                    .into(),
            );
        }
        card_children.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children(toggle_row)
                .into(),
        );

        if expanded {
            if ctx.inspected == Some(id) {
                if ctx.offers.is_empty() {
                    card_children.push(
                        TextBlock::new()
                            .text("No offers available")
                            .font_size(12.0)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .into(),
                    );
                } else {
                    for offer_val in ctx.offers.iter() {
                        card_children.push(build_offer_card(offer_val, id, true, sender.clone()));
                    }
                }
            } else {
                card_children.push(ProgressBar::new().is_indeterminate(true).into());
            }
        }
    }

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
                .children(card_children),
        )
        .into()
}

fn build_offer_card(
    offer: &serde_json::Value,
    req_id: i64,
    in_batch: bool,
    sender: LocalSender<AppMessage>,
) -> View {
    let idx = offer.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let source = offer.get("source").and_then(|v| v.as_str()).unwrap_or("");
    let label = offer.get("label").and_then(|v| v.as_str()).unwrap_or("");
    let detail = offer.get("detail").and_then(|v| v.as_str()).unwrap_or("");
    let peer = offer.get("peer").and_then(|v| v.as_str());
    let url = offer
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let can_album = offer
        .get("can_album")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let can_choose = offer
        .get("can_choose")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let tracklist: Vec<&str> = offer
        .get("tracklist")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut lines: Vec<View> = vec![
        TextBlock::new()
            .text(label)
            .font_size(12.5)
            .text_wrapping(TextWrapping::Wrap)
            .into(),
        TextBlock::new()
            .text(if detail.is_empty() {
                source.to_owned()
            } else {
                format!("{source} · {detail}")
            })
            .font_size(11.5)
            .foreground(Brush::Solid(TEXT_MUTED))
            .text_wrapping(TextWrapping::Wrap)
            .into(),
    ];
    if let Some(p) = peer {
        lines.push(
            TextBlock::new()
                .text(p)
                .font_size(11.0)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }
    if !tracklist.is_empty() {
        let preview = tracklist
            .iter()
            .take(6)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        let suffix = if tracklist.len() > 6 {
            format!("\n… +{} more", tracklist.len() - 6)
        } else {
            String::new()
        };
        lines.push(
            TextBlock::new()
                .text(format!("{} tracks:\n{preview}{suffix}", tracklist.len()))
                .font_size(11.0)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }

    let mut btns: Vec<View> = Vec::new();
    if can_choose {
        let s_choose = sender.clone();
        btns.push(
            Button::new()
                .content(if in_batch {
                    "Select Offer"
                } else {
                    "Select & Review…"
                })
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    if in_batch {
                        let _ = s_choose.send(AppMessage::DiscoveryBatchEdit(serde_json::json!({
                            "kind": "offer",
                            "target": req_id,
                            "option": idx,
                        })));
                    } else {
                        let _ = s_choose.send(AppMessage::DiscoverySelectOfferDirect {
                            id: req_id,
                            option: idx,
                        });
                    }
                })
                .into(),
        );
    }
    if can_album {
        let s_alb = sender.clone();
        btns.push(
            Button::new()
                .content("View Album")
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    let _ = s_alb.send(AppMessage::DiscoveryCommand(
                        serde_json::json!({"action":"album","id":req_id,"option":idx}).to_string(),
                    ));
                })
                .into(),
        );
    }
    if let Some(u) = url {
        btns.push(
            Button::new()
                .content("Open Page")
                .padding(Thickness::xy(8.0, 3.0))
                .on_click(move || {
                    let _ = crate::os_win::open_with_default_app(&u);
                })
                .into(),
        );
    }
    if !btns.is_empty() {
        lines.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children(btns)
                .into(),
        );
    }

    Border::new()
        .padding(Thickness::uniform(8.0))
        .corner_radius(5.0)
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::uniform(1.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(4.0)
                .children(lines),
        )
        .into()
}

pub fn build_discovery_inspector(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let d = &state.discovery;
    if !d.configured {
        return inspector_shell(
            Border::new()
                .padding(Thickness::uniform(24.0))
                .content(
                    TextBlock::new()
                        .text("Configure Discovery in Settings")
                        .foreground(Brush::Solid(TEXT_MUTED))
                        .horizontal_alignment(HorizontalAlignment::Center),
                )
                .into(),
        );
    }

    let tab_group = match state.discovery_tab {
        DiscoveryTab::Wanted => "Wanted",
        DiscoveryTab::Downloaded => "Downloaded",
        DiscoveryTab::Filed => "Filed",
        DiscoveryTab::Excluded => "Excluded",
    };

    let selected_rows: Vec<&serde_json::Value> = d
        .rows
        .iter()
        .filter(|r| {
            let k = r.get("key").and_then(|v| v.as_str()).unwrap_or("");
            row_group(r).eq_ignore_ascii_case(tab_group)
                && (state.discovery_selected_keys.contains(k)
                    || state.discovery_selected_key.as_deref() == Some(k))
        })
        .collect();
    let selected_ids: Vec<i64> = selected_rows.iter().filter_map(|r| row_id(r)).collect();
    let all_wanted_ids = wanted_request_ids(d);

    let active_jobs: Vec<&serde_json::Value> = d
        .jobs
        .iter()
        .filter(|j| {
            matches!(
                j.get("state").and_then(|v| v.as_str()).unwrap_or(""),
                "queued" | "running" | "browser" | "opened" | "failed"
            )
        })
        .collect();
    let archives: Vec<String> = if state.discovery_tab == DiscoveryTab::Downloaded {
        d.archives
            .iter()
            .filter_map(|a| {
                a.as_str()
                    .or_else(|| a.get("path").and_then(|v| v.as_str()))
                    .map(str::to_owned)
            })
            .collect()
    } else {
        Vec::new()
    };

    let mut sections: Vec<View> = Vec::new();

    if selected_rows.len() == 1 {
        let row = selected_rows[0];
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
        let group = row_group(row).to_owned();
        let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let detail = row.get("detail").and_then(|v| v.as_str()).unwrap_or("");
        let source = row.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let url = row
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let path = row
            .get("path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let local_title = row
            .get("local_title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let candidate_title = row
            .get("candidate_title")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let candidate_path = row
            .get("candidate_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let req_id = row_id(row);

        sections.push(
            TextBlock::new()
                .text(&title)
                .font_size(15.0)
                .text_wrapping(TextWrapping::Wrap)
                .is_text_selection_enabled(true)
                .into(),
        );
        if !source.is_empty() {
            sections.push(
                TextBlock::new()
                    .text(source)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .into(),
            );
        }
        if !detail.is_empty() {
            sections.push(
                TextBlock::new()
                    .text(detail)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        sections.push(pill(status, ACCENT_BLUE));

        if let Some(id) = req_id
            && let Some(job) = d
                .jobs
                .iter()
                .find(|j| j.get("id").and_then(|v| v.as_i64()) == Some(id))
            && let Some(off) = job.get("offer").and_then(|v| v.as_str())
            && !off.is_empty()
        {
            sections.push(
                TextBlock::new()
                    .text(format!("Selected offer: {off}"))
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }

        // Candidate match or Excluded library match callouts
        if group.eq_ignore_ascii_case("Excluded")
            && let Some(matched) = local_title
        {
            let s_rest = sender.clone();
            let k_rest = key.clone();
            sections.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(6.0)
                            .children((
                                TextBlock::new()
                                    .text(format!("Matched in library: {matched}"))
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .text_wrapping(TextWrapping::Wrap),
                                Button::new().content("Move to Filed").on_click(move || {
                                    let _ = s_rest.send(AppMessage::DiscoveryCommand(
                                        serde_json::json!({"action":"exclude","key":k_rest})
                                            .to_string(),
                                    ));
                                }),
                            )),
                    )
                    .into(),
            );
        } else if let (Some(ct), Some(cp), Some(id)) = (candidate_title, candidate_path, req_id) {
            let s_ok = sender.clone();
            let s_no = sender.clone();
            let k_no = key.clone();
            sections.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(6.0)
                            .children((
                                TextBlock::new()
                                    .text(format!("Candidate: {ct}"))
                                    .font_size(12.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .text_wrapping(TextWrapping::Wrap),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(6.0)
                                    .children((
                                        Button::new().content("Confirm Match").on_click(
                                            move || {
                                                let _ = s_ok.send(AppMessage::DiscoveryCommand(
                                                    serde_json::json!({"action":"match","id":id,"path":cp}).to_string(),
                                                ));
                                            },
                                        ),
                                        Button::new().content("Dismiss").on_click(move || {
                                            let _ = s_no.send(AppMessage::DiscoveryCommand(
                                                serde_json::json!({"action":"dismiss_match","key":k_no}).to_string(),
                                            ));
                                        }),
                                    )),
                            )),
                    )
                    .into(),
            );
        }

        // Primary acquisition button for Wanted items
        if let Some(id) = req_id
            && group.eq_ignore_ascii_case("Wanted")
        {
            let s_rev = sender.clone();
            sections.push(
                Button::new()
                    .content("Review Acquisition…")
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .on_click(move || {
                        let _ = s_rev.send(AppMessage::DiscoveryReviewBatch(vec![id]));
                    })
                    .into(),
            );
        }

        if d.live && group.eq_ignore_ascii_case("Downloaded") {
            let s_file = sender.clone();
            let k_file = key.clone();
            let label = if status.eq_ignore_ascii_case("Retry") {
                "Retry Filing"
            } else {
                "Approve Filing"
            };
            sections.push(
                Button::new()
                    .content(label)
                    .on_click(move || {
                        let _ = s_file.send(AppMessage::DiscoveryCommand(
                            serde_json::json!({"action":"review_file","key":k_file}).to_string(),
                        ));
                    })
                    .into(),
            );
        }

        // Review Actions menu + quick links
        let mut quick_links: Vec<View> = Vec::new();
        if let Some(u) = url {
            quick_links.push(
                Button::new()
                    .content("Open Original")
                    .on_click(move || {
                        let _ = crate::os_win::open_with_default_app(&u);
                    })
                    .into(),
            );
        }
        if let Some(p) = path {
            quick_links.push(
                Button::new()
                    .content("Reveal File")
                    .on_click(move || {
                        let _ = crate::os_win::reveal_in_explorer(std::path::Path::new(&p));
                    })
                    .into(),
            );
        }
        let insp_jobs = jobs_state_map(d);
        quick_links.push(
            Button::new()
                .content("Review Actions ▾")
                .menu(build_rows_context_menu(
                    &[row],
                    d.live,
                    d.searching_soulseek_id,
                    &insp_jobs,
                    false,
                    sender.clone(),
                ))
                .into(),
        );
        sections.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children(quick_links)
                .into(),
        );

        // Inline Offers & Albums for a Wanted track
        if let Some(id) = req_id
            && group.eq_ignore_ascii_case("Wanted")
        {
            let offer_warning = row
                .get("offer_warning")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            let searching_slsk = d.searching_soulseek_id == Some(id);
            let s_ref = sender.clone();
            let s_slsk = sender.clone();
            let t_slsk = title.to_owned();
            sections.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        Border::new()
                            .grid_column(0)
                            .content(section_header("Offers & Albums")),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(4.0)
                            .grid_column(1)
                            .children((
                                Button::new()
                                    .content(if searching_slsk {
                                        "Searching…"
                                    } else {
                                        "Alt Soulseek…"
                                    })
                                    .is_enabled(d.searching_soulseek_id.is_none())
                                    .padding(Thickness::xy(8.0, 2.0))
                                    .on_click(move || {
                                        let _ =
                                            s_slsk.send(AppMessage::DiscoveryOpenSoulseekSearch {
                                                id,
                                                title: t_slsk.clone(),
                                            });
                                    }),
                                Button::new()
                                    .content("Refresh")
                                    .padding(Thickness::xy(8.0, 2.0))
                                    .on_click(move || {
                                        let _ = s_ref.send(AppMessage::DiscoveryCommand(
                                            serde_json::json!({"action":"refresh_offers","id":id})
                                                .to_string(),
                                        ));
                                    }),
                            )),
                    ))
                    .into(),
            );
            if let Some(warn) = offer_warning {
                sections.push(callout(warn, TONE_WARN));
            }
            if d.inspected == Some(id) {
                if d.offers.is_empty() {
                    sections.push(
                        TextBlock::new()
                            .text(
                                "No offers found yet — click Refresh or check Sources in Settings.",
                            )
                            .font_size(11.5)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap)
                            .into(),
                    );
                } else {
                    for offer_val in &d.offers {
                        sections.push(build_offer_card(offer_val, id, false, sender.clone()));
                    }
                }
            } else {
                sections.push(ProgressBar::new().is_indeterminate(true).into());
            }
        }
    } else if selected_rows.len() > 1 {
        let insp_jobs = jobs_state_map(d);
        sections.push(
            TextBlock::new()
                .text(format!("{} selected", selected_rows.len()))
                .font_size(15.0)
                .into(),
        );
        sections.push(
            Button::new()
                .content("Review Actions ▾")
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .menu(build_rows_context_menu(
                    &selected_rows,
                    d.live,
                    d.searching_soulseek_id,
                    &insp_jobs,
                    false,
                    sender.clone(),
                ))
                .into(),
        );
        if !selected_ids.is_empty() && state.discovery_tab == DiscoveryTab::Wanted {
            let s_rev = sender.clone();
            let ids_c = selected_ids.clone();
            sections.push(
                Button::new()
                    .content(format!("Review Selected Batch ({})…", selected_ids.len()))
                    .horizontal_alignment(HorizontalAlignment::Stretch)
                    .on_click(move || {
                        let _ = s_rev.send(AppMessage::DiscoveryReviewBatch(ids_c.clone()));
                    })
                    .into(),
            );
        }
        if d.live && state.discovery_tab == DiscoveryTab::Downloaded {
            let filing_keys: Vec<String> = selected_rows
                .iter()
                .filter(|r| row_group(r).eq_ignore_ascii_case("Downloaded"))
                .filter_map(|r| r.get("key").and_then(|v| v.as_str()).map(str::to_owned))
                .collect();
            if !filing_keys.is_empty() {
                let s_file = sender.clone();
                let n = filing_keys.len();
                sections.push(
                    Button::new()
                        .content(format!("Approve Filing ({n})"))
                        .horizontal_alignment(HorizontalAlignment::Stretch)
                        .on_click(move || {
                            let cmds: Vec<String> = filing_keys
                                .iter()
                                .map(|key| {
                                    serde_json::json!({"action":"review_file","key":key})
                                        .to_string()
                                })
                                .collect();
                            let _ = s_file.send(AppMessage::DiscoveryBatchCommands {
                                cmds,
                                remove_keys: filing_keys.clone(),
                            });
                        })
                        .into(),
                );
            }
        }
    } else {
        sections.push(
            TextBlock::new()
                .text("Select a Discovery track to inspect offers and acquisition options.")
                .font_size(12.5)
                .foreground(Brush::Solid(TEXT_MUTED))
                .text_wrapping(TextWrapping::Wrap)
                .into(),
        );
    }

    if state.discovery_tab == DiscoveryTab::Wanted && !all_wanted_ids.is_empty() {
        let s_all = sender.clone();
        let n = all_wanted_ids.len();
        sections.push(
            Button::new()
                .content(format!("Review All Wanted ({n})…"))
                .horizontal_alignment(HorizontalAlignment::Stretch)
                .on_click(move || {
                    let _ = s_all.send(AppMessage::DiscoveryReviewBatch(all_wanted_ids.clone()));
                })
                .into(),
        );
    }

    // Archives to Review (Downloaded tab)
    if !archives.is_empty() {
        sections.push(section_header(format!(
            "Archives to Review ({})",
            archives.len()
        )));
        for path in archives {
            let name = std::path::Path::new(&path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&path)
                .to_owned();
            let p_k = path.clone();
            let p_v = path.clone();
            let s_k = sender.clone();
            let s_v = sender.clone();
            sections.push(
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
                                    .text(name)
                                    .font_size(12.0)
                                    .text_wrapping(TextWrapping::Wrap),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(6.0)
                                    .children((
                                        Button::new()
                                            .content("Keep ZIP")
                                            .padding(Thickness::xy(8.0, 2.0))
                                            .on_click(move || {
                                                let _ = s_k.send(AppMessage::DiscoveryCommand(
                                                    serde_json::json!({"action":"review_archive","path":p_k,"keep":true}).to_string(),
                                                ));
                                            }),
                                        Button::new()
                                            .content("Verify for Cleanup")
                                            .padding(Thickness::xy(8.0, 2.0))
                                            .is_enabled(d.live)
                                            .on_click(move || {
                                                let _ = s_v.send(AppMessage::DiscoveryCommand(
                                                    serde_json::json!({"action":"review_archive","path":p_v,"keep":false}).to_string(),
                                                ));
                                            }),
                                    )),
                            )),
                    )
                    .into(),
            );
        }
    }

    // Active Acquisition Jobs (1:1 port of macOS `DiscoveryJobView`)
    if !active_jobs.is_empty() {
        sections.push(section_header(format!(
            "Acquisition ({})",
            active_jobs.len()
        )));
        let bc_ready = bandcamp_cart_configured(state);
        for job in active_jobs {
            let jid = job.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let name = job.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let jstate = job.get("state").and_then(|v| v.as_str()).unwrap_or("");
            let note = job.get("note").and_then(|v| v.as_str()).unwrap_or("");
            let price = job.get("price").and_then(|v| v.as_str()).unwrap_or("");
            let url = job
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cart_item = job.get("cart_item").filter(|v| !v.is_null()).cloned();

            let state_label = if cart_item.is_some() {
                "Approved"
            } else {
                jstate
            };
            let sub = if note.is_empty() {
                state_label.to_owned()
            } else {
                format!("{state_label} · {note}")
            };

            let mut jbtns: Vec<View> = Vec::new();
            if let Some(u) = url
                && matches!(jstate, "browser" | "opened")
            {
                jbtns.push(
                    Button::new()
                        .content("Open Release")
                        .padding(Thickness::xy(8.0, 2.0))
                        .on_click(move || {
                            let _ = crate::os_win::open_with_default_app(&u);
                        })
                        .into(),
                );
            }
            if matches!(
                jstate,
                "browser" | "opened" | "queued" | "running" | "failed"
            ) {
                let s_pick = sender.clone();
                jbtns.push(
                    Button::new()
                        .content("Choose File…")
                        .padding(Thickness::xy(8.0, 2.0))
                        .on_click(move || {
                            let _ = s_pick.send(AppMessage::DiscoveryPickLocalFile { id: jid });
                        })
                        .into(),
                );
            }
            if d.live
                && let Some(ci) = cart_item
            {
                if bc_ready {
                    let s_c = sender.clone();
                    jbtns.push(
                        Button::new()
                            .content(if price.is_empty() {
                                "Add to Cart".to_owned()
                            } else {
                                format!("Add to Cart ({price})")
                            })
                            .padding(Thickness::xy(8.0, 2.0))
                            .is_enabled(!d.cart_busy)
                            .on_click(move || {
                                let _ = s_c.send(AppMessage::DiscoveryCommand(
                                    serde_json::json!({"action":"add_to_cart","items":[ci]})
                                        .to_string(),
                                ));
                            })
                            .into(),
                    );
                } else {
                    let s_s = sender.clone();
                    jbtns.push(
                        Button::new()
                            .content("Set Up Bandcamp Cart…")
                            .padding(Thickness::xy(8.0, 2.0))
                            .on_click(move || {
                                let _ = s_s.send(AppMessage::OpenSettings);
                            })
                            .into(),
                    );
                }
            }
            if d.live && jstate == "failed" {
                let s_r = sender.clone();
                jbtns.push(
                    Button::new()
                        .content("Retry")
                        .padding(Thickness::xy(8.0, 2.0))
                        .on_click(move || {
                            let _ = s_r.send(AppMessage::DiscoveryCommand(
                                serde_json::json!({"action":"retry","id":jid}).to_string(),
                            ));
                        })
                        .into(),
                );
            }
            if d.live && matches!(jstate, "queued" | "running") {
                let s_x = sender.clone();
                jbtns.push(
                    Button::new()
                        .content("Cancel")
                        .padding(Thickness::xy(8.0, 2.0))
                        .on_click(move || {
                            let _ = s_x.send(AppMessage::DiscoveryCommand(
                                serde_json::json!({"action":"cancel","id":jid}).to_string(),
                            ));
                        })
                        .into(),
                );
            }

            let mut jrows: Vec<View> = vec![
                TextBlock::new()
                    .text(name)
                    .font_size(12.5)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
                TextBlock::new()
                    .text(sub)
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            ];
            if !jbtns.is_empty() {
                jrows.push(
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(6.0)
                        .children(jbtns)
                        .into(),
                );
            }
            sections.push(
                Border::new()
                    .padding(Thickness::uniform(8.0))
                    .corner_radius(5.0)
                    .background(Brush::Solid(BG_ELEVATED))
                    .content(
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .spacing(4.0)
                            .children(jrows),
                    )
                    .into(),
            );
        }
    }

    inspector_shell(
        Border::new()
            .padding(Thickness::new(14.0, 14.0, 18.0, 14.0))
            .content(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(10.0)
                    .children(sections),
            )
            .into(),
    )
}

fn inspector_shell(inner: View) -> View {
    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(1.0, 0.0, 0.0, 0.0))
        .content(
            ScrollViewer::new()
                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                .content(inner),
        )
        .into()
}

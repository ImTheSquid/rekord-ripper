//! Activity drawer/panel: Discovery summary + Bandcamp Cart + Stop,
//! Needs Review, Cover/PhaseIt/Shop/Download progress, Pending Queue, and Notices.

use rekord_ripper::pending::State as PendingState;
use rekord_ripper::session::shop::DownloadStage;
use rekord_ripper::session::{NoticeAction, StatusLevel};
use windows_reactor::*;

use crate::core_worker::AnalyzeProgressKind;
use crate::messages::AppMessage;
use crate::state::{AppScope, AppState};
use crate::ui::{
    BG_ELEVATED, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED, TONE_BAD, TONE_GOOD, TONE_WARN,
    section_header,
};

pub fn build_activity_panel(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let mut blocks: Vec<View> = Vec::new();

    // Header
    let s_close = sender.clone();
    blocks.push(
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .children((
                TextBlock::new()
                    .text("Activity")
                    .font_size(16.0)
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Button::new()
                    .content("✕")
                    .padding(Thickness::xy(8.0, 3.0))
                    .grid_column(1)
                    .on_click(move || {
                        let _ = s_close.send(AppMessage::ToggleActivity);
                    }),
            ))
            .into(),
    );

    // 1. Discovery summary
    if state.discovery.configured {
        let mut d_items: Vec<View> = vec![section_header("Discovery")];
        if !state.discovery.downloads.is_empty() {
            d_items.push(
                TextBlock::new()
                    .text(&state.discovery.downloads)
                    .font_size(12.5)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        let sc_loading = state.discovery.loading_row_count();
        if state.discovery.syncing || sc_loading > 0 {
            let msg = if state.discovery.syncing {
                format!("Syncing {}…", state.discovery.sync_source_label())
            } else {
                format!(
                    "Loading metadata for {sc_loading} {}…",
                    if sc_loading == 1 { "track" } else { "tracks" }
                )
            };
            d_items.push(
                TextBlock::new()
                    .text(msg)
                    .font_size(12.0)
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
            d_items.push(ProgressBar::new().is_indeterminate(true).into());
        }
        if let Some(ref err) = state.discovery.error {
            d_items.push(
                TextBlock::new()
                    .text(&err.message)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TONE_BAD))
                    .text_wrapping(TextWrapping::Wrap)
                    .is_text_selection_enabled(true)
                    .into(),
            );
        } else if !state.discovery.status.is_empty() {
            d_items.push(
                TextBlock::new()
                    .text(&state.discovery.status)
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        if !state.discovery.library_status.is_empty()
            && state
                .discovery
                .error
                .as_ref()
                .is_none_or(|e| e.message != state.discovery.library_status)
        {
            d_items.push(
                TextBlock::new()
                    .text(&state.discovery.library_status)
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .text_wrapping(TextWrapping::Wrap)
                    .into(),
            );
        }
        if !state.discovery.sync_issues.is_empty() {
            let count = state.discovery.sync_issues.len();
            let arrow = if state.activity_sync_history_expanded {
                "▾"
            } else {
                "▸"
            };
            let s_toggle = sender.clone();
            d_items.push(
                Button::new()
                    .content(format!("{arrow} Sync history ({count})"))
                    .padding(Thickness::xy(8.0, 4.0))
                    .horizontal_alignment(HorizontalAlignment::Left)
                    .on_click(move || {
                        let _ = s_toggle.send(AppMessage::ToggleSyncHistory);
                    })
                    .into(),
            );
            if state.activity_sync_history_expanded {
                let history_rows: Vec<View> = state
                    .discovery
                    .sync_issues
                    .iter()
                    .rev()
                    .map(|issue| {
                        TextBlock::new()
                            .text(issue)
                            .font_size(11.5)
                            .foreground(Brush::Solid(TEXT_MUTED))
                            .text_wrapping(TextWrapping::Wrap)
                            .is_text_selection_enabled(true)
                            .into()
                    })
                    .collect();
                d_items.push(
                    Border::new()
                        .padding(Thickness::xy(10.0, 8.0))
                        .corner_radius(6.0)
                        .background(Brush::Solid(BG_SURFACE))
                        .border_brush(Brush::Solid(BORDER_SUBTLE))
                        .border_thickness(Thickness::uniform(1.0))
                        .content(
                            ScrollViewer::new()
                                .max_height(200.0)
                                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                                .vertical_scroll_bar_visibility(ScrollBarVisibility::Auto)
                                .content(
                                    StackPanel::new()
                                        .orientation(Orientation::Vertical)
                                        .spacing(6.0)
                                        .children(history_rows),
                                ),
                        )
                        .into(),
                );
            }
        }
        if !state.discovery.cart_status.is_empty() {
            d_items.push(
                TextBlock::new()
                    .text(format!("Bandcamp · {}", state.discovery.cart_status))
                    .font_size(12.0)
                    .into(),
            );
        }
        let s_open_d = sender.clone();
        let s_stop_c = sender.clone();
        let mut d_btns: Vec<View> = vec![
            Button::new()
                .content("Open Discovery")
                .on_click(move || {
                    let _ = s_open_d.send(AppMessage::SelectScope(AppScope::Discovery));
                })
                .into(),
            Button::new()
                .content("View Bandcamp Cart")
                .on_click(|| {
                    let _ = crate::os_win::open_with_default_app("https://bandcamp.com/cart");
                })
                .into(),
        ];
        if state.discovery.cart_busy {
            d_btns.push(
                Button::new()
                    .content("Stop")
                    .on_click(move || {
                        let _ = s_stop_c.send(AppMessage::DiscoveryCommand(
                            r#"{"action":"stop_cart"}"#.into(),
                        ));
                    })
                    .into(),
            );
        }
        d_items.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children(d_btns)
                .into(),
        );
        blocks.push(card(d_items));
    }

    // 2. Needs Review
    let waiting_cover = state.cover_review.is_some() && !state.cover_review_presented;
    if !state.confirmations.is_empty() || waiting_cover {
        let mut r_items: Vec<View> = vec![section_header("Needs Review")];
        for c in &state.confirmations {
            let kind = c.kind;
            let s_rev = sender.clone();
            r_items.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        TextBlock::new()
                            .text(&c.view.title)
                            .font_size(12.5)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        Button::new()
                            .content("Review…")
                            .grid_column(1)
                            .on_click(move || {
                                let _ = s_rev.send(AppMessage::PresentConfirm(kind));
                            }),
                    ))
                    .into(),
            );
        }
        if waiting_cover {
            let s_cr = sender.clone();
            r_items.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        TextBlock::new()
                            .text("Cover art search ready")
                            .font_size(12.5)
                            .vertical_alignment(VerticalAlignment::Center)
                            .grid_column(0),
                        Button::new()
                            .content("Review…")
                            .grid_column(1)
                            .on_click(move || {
                                let _ = s_cr.send(AppMessage::OpenCoverReview);
                            }),
                    ))
                    .into(),
            );
        }
        blocks.push(card(r_items));
    }

    // 3. Cover art progress
    if matches!(state.cover_status.kind.as_str(), "searching" | "applying") {
        let title = if state.cover_status.kind == "applying" {
            "Downloading Cover Art"
        } else {
            "Searching Cover Art"
        };
        let mut items: Vec<View> = vec![
            section_header(title),
            TextBlock::new()
                .text(&state.cover_status.text)
                .font_size(12.0)
                .into(),
        ];
        if state.cover_status.total > 1 {
            items.push(
                ProgressBar::new()
                    .maximum(state.cover_status.total as f64)
                    .value(state.cover_status.done as f64)
                    .into(),
            );
        } else {
            items.push(ProgressBar::new().is_indeterminate(true).into());
        }
        blocks.push(card(items));
    }

    // 4. PhaseIt progress
    if matches!(
        state.analyze_progress.kind,
        AnalyzeProgressKind::Downloading | AnalyzeProgressKind::Running
    ) {
        let title = if state.analyze_progress.kind == AnalyzeProgressKind::Downloading {
            "PhaseIt Model"
        } else {
            "Analyzing Beat Grids"
        };
        let mut items: Vec<View> = vec![
            section_header(title),
            TextBlock::new()
                .text(&state.analyze_progress.text)
                .font_size(12.0)
                .into(),
        ];
        if state.analyze_progress.total > 0 {
            items.push(
                ProgressBar::new()
                    .maximum(state.analyze_progress.total as f64)
                    .value(state.analyze_progress.done as f64)
                    .into(),
            );
        } else {
            items.push(ProgressBar::new().is_indeterminate(true).into());
        }
        blocks.push(card(items));
    }

    // 5. Shop search progress
    if state.shop_progress.busy {
        let mut items: Vec<View> = vec![
            section_header("Searching"),
            TextBlock::new()
                .text(&state.shop_progress.text)
                .font_size(12.0)
                .into(),
        ];
        if state.shop_progress.total > 1 {
            items.push(
                ProgressBar::new()
                    .maximum(state.shop_progress.total as f64)
                    .value(state.shop_progress.done as f64)
                    .into(),
            );
        } else {
            items.push(ProgressBar::new().is_indeterminate(true).into());
        }
        blocks.push(card(items));
    }

    // 6. Active Downloads
    if !state.downloads.is_empty() {
        let mut d_rows: Vec<View> = vec![section_header("Downloading")];
        for dl in &state.downloads {
            let iref = dl.item_ref.clone();
            let s_c = sender.clone();
            let stage_txt = match dl.stage {
                DownloadStage::Waiting => "Waiting…",
                DownloadStage::Running => {
                    if dl.note.is_empty() {
                        "Downloading…"
                    } else {
                        dl.note.as_str()
                    }
                }
                DownloadStage::Cancelling => "Cancelling…",
            };
            d_rows.push(
                Grid::new()
                    .columns([GridLength::Star(1.0), GridLength::Auto])
                    .children((
                        StackPanel::new()
                            .orientation(Orientation::Vertical)
                            .grid_column(0)
                            .children((
                                TextBlock::new().text(&dl.what).font_size(12.0),
                                TextBlock::new()
                                    .text(stage_txt)
                                    .font_size(11.0)
                                    .foreground(Brush::Solid(TEXT_MUTED)),
                            )),
                        Button::new()
                            .content("Cancel")
                            .is_enabled(dl.stage != DownloadStage::Cancelling)
                            .grid_column(1)
                            .on_click(move || {
                                let _ = s_c.send(AppMessage::CancelFetch(iref.clone()));
                            }),
                    ))
                    .into(),
            );
        }
        blocks.push(card(d_rows));
    }

    // 7. Pending Downloads Queue
    if !state.queue_entries.is_empty() {
        let mut q_rows: Vec<View> = vec![section_header("Downloads Queue")];
        for e in &state.queue_entries {
            let eid = e.id;
            let s_f = sender.clone();
            let s_r = sender.clone();
            let s_fg = sender.clone();
            let fname = e
                .acquired_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| e.acquired_path.display().to_string());
            let label = e
                .src_title
                .as_deref()
                .filter(|t| !t.is_empty())
                .unwrap_or(fname.as_str());
            let mut row_btns: Vec<View> = Vec::new();
            if matches!(e.state, PendingState::Rejected) {
                row_btns.push(
                    Button::new()
                        .content("Force…")
                        .padding(Thickness::xy(6.0, 2.0))
                        .on_click(move || {
                            let _ = s_f.send(AppMessage::StartForce(eid));
                        })
                        .into(),
                );
                row_btns.push(
                    Button::new()
                        .content("Retry")
                        .padding(Thickness::xy(6.0, 2.0))
                        .on_click(move || {
                            let _ = s_r.send(AppMessage::RetryEntry(eid));
                        })
                        .into(),
                );
            } else if matches!(e.state, PendingState::Expired) {
                row_btns.push(
                    Button::new()
                        .content("Retry")
                        .padding(Thickness::xy(6.0, 2.0))
                        .on_click(move || {
                            let _ = s_r.send(AppMessage::RetryEntry(eid));
                        })
                        .into(),
                );
            }
            row_btns.push(
                Button::new()
                    .content("Forget")
                    .padding(Thickness::xy(6.0, 2.0))
                    .on_click(move || {
                        let _ = s_fg.send(AppMessage::ForgetEntry(eid));
                    })
                    .into(),
            );
            q_rows.push(
                StackPanel::new()
                    .orientation(Orientation::Vertical)
                    .spacing(2.0)
                    .children((
                        TextBlock::new().text(label).font_size(12.0),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(6.0)
                            .children((
                                TextBlock::new()
                                    .text(state.queue_entry_label(e))
                                    .font_size(11.0)
                                    .foreground(Brush::Solid(TEXT_MUTED))
                                    .vertical_alignment(VerticalAlignment::Center),
                                StackPanel::new()
                                    .orientation(Orientation::Horizontal)
                                    .spacing(4.0)
                                    .children(row_btns),
                            )),
                    ))
                    .into(),
            );
        }
        let s_imp = sender.clone();
        let s_chk = sender.clone();
        let s_clr = sender.clone();
        q_rows.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(6.0)
                .children((
                    Button::new().content("Import").on_click(move || {
                        let _ = s_imp.send(AppMessage::StartImport);
                    }),
                    Button::new().content("Check").on_click(move || {
                        let _ = s_chk.send(AppMessage::StartApply);
                    }),
                    Button::new().content("Clear…").on_click(move || {
                        let _ = s_clr.send(AppMessage::StartClearQueue);
                    }),
                ))
                .into(),
        );
        blocks.push(card(q_rows));
    }

    // 8. Recent Notices
    {
        let mut n_rows: Vec<View> = vec![section_header("Recent")];
        if state.notices.is_empty() {
            n_rows.push(
                TextBlock::new()
                    .text("No recent activity")
                    .font_size(12.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .into(),
            );
        } else {
            for n in state.notices.iter().rev().take(40) {
                let col = match n.level {
                    StatusLevel::Ok => TONE_GOOD,
                    StatusLevel::Warn => TONE_WARN,
                    StatusLevel::Err => TONE_BAD,
                    StatusLevel::Info => TEXT_MUTED,
                };
                let mut row_items: Vec<View> = vec![
                    TextBlock::new()
                        .text(&n.text)
                        .font_size(12.0)
                        .foreground(Brush::Solid(col))
                        .text_wrapping(TextWrapping::Wrap)
                        .is_text_selection_enabled(true)
                        .grid_column(0)
                        .into(),
                ];
                let txt_copy = n.text.clone();
                let s_copy = sender.clone();
                let mut btns: Vec<View> = vec![
                    Button::new()
                        .content("Copy")
                        .padding(Thickness::xy(6.0, 2.0))
                        .on_click(move || {
                            let _ = s_copy.send(AppMessage::CopyText(txt_copy.clone()));
                        })
                        .into(),
                ];
                if let Some(step) = notice_step_label(n.action.as_ref()) {
                    let nid = n.id;
                    let s_act = sender.clone();
                    btns.push(
                        Button::new()
                            .content(step)
                            .padding(Thickness::xy(6.0, 2.0))
                            .on_click(move || {
                                let _ = s_act.send(AppMessage::PerformNotice(nid));
                            })
                            .into(),
                    );
                }
                row_items.push(
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(4.0)
                        .grid_column(1)
                        .children(btns)
                        .into(),
                );
                n_rows.push(
                    Grid::new()
                        .columns([GridLength::Star(1.0), GridLength::Auto])
                        .column_spacing(6.0)
                        .children(row_items)
                        .into(),
                );
            }
        }
        blocks.push(card(n_rows));
    }

    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(1.0, 0.0, 0.0, 0.0))
        .content(
            ScrollViewer::new()
                .horizontal_scroll_bar_visibility(ScrollBarVisibility::Disabled)
                .content(
                    Border::new()
                        .padding(Thickness::new(12.0, 12.0, 18.0, 12.0))
                        .content(
                            StackPanel::new()
                                .orientation(Orientation::Vertical)
                                .spacing(10.0)
                                .children(blocks),
                        ),
                ),
        )
        .into()
}

fn card(children: Vec<View>) -> View {
    Border::new()
        .padding(Thickness::uniform(10.0))
        .corner_radius(6.0)
        .background(Brush::Solid(BG_ELEVATED))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(6.0)
                .children(children),
        )
        .into()
}

pub fn notice_step_label(action: Option<&NoticeAction>) -> Option<&'static str> {
    match action? {
        NoticeAction::OpenBuyPage { .. } => Some("Open"),
        NoticeAction::Research { .. } => Some("Re-search"),
        NoticeAction::ImportDownloads => Some("Import"),
        NoticeAction::CheckDownloads => Some("Check"),
        NoticeAction::ForceEntry { .. } => Some("Force…"),
        NoticeAction::ForgetEntry { .. } => Some("Forget"),
        NoticeAction::Review(_) => Some("Review…"),
        NoticeAction::UndoPlaylistEdit { .. } => Some("Undo"),
        NoticeAction::AllowWritesWhileRunning => Some("Allow Writes…"),
        NoticeAction::FillBasket | NoticeAction::NextBasketBatch { .. } => None,
    }
}

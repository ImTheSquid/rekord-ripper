//! Native Windows `MenuBar` (`File`, `Edit`, `View`, `Library`, `Help`)
//! matching `macos/app/Sources/RekordRipper/AppCommands.swift`.

use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::{AppState, MoveDir};

pub fn build_menu_bar(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let has_sel = !state.selection.is_empty();
    let analyze_busy = matches!(
        state.analyze_progress.kind,
        crate::core_worker::AnalyzeProgressKind::Downloading
            | crate::core_worker::AnalyzeProgressKind::Running
    );
    let cover_busy = matches!(state.cover_status.kind.as_str(), "searching" | "applying");
    let selected = state.selected_tracks();
    let any_unlocked = selected.iter().any(|t| !t.row.locked);
    let any_locked = selected.iter().any(|t| t.row.locked);
    let single_art_src = if selected.len() == 1 {
        selected[0]
            .artwork_path
            .as_ref()
            .map(|_| selected[0].row.id.clone())
    } else {
        None
    };
    let can_paste_art = state
        .copied_artwork_track_id
        .as_ref()
        .is_some_and(|src| state.selection.iter().any(|id| id != src) && state.deck_can_write());
    let paste_label = state
        .copied_artwork_track_id
        .as_deref()
        .and_then(|id| state.track_by_id(id))
        .map(|t| {
            format!(
                "Paste Cover Art from \"{}\"",
                crate::state::display_title(&t.row)
            )
        })
        .unwrap_or_else(|| "Paste Cover Art".into());
    let can_reorder = state.can_reorder_playlist();

    let s_file = sender.clone();
    let file_menu = Menu::new(
        [
            MenuItem::item("new_playlist", "New Playlist… (Ctrl+N)"),
            MenuItem::item("import_local", "Import Local Files… (Ctrl+O)"),
            MenuItem::separator("f_sep1"),
            MenuItem::item("settings", "Settings… (Ctrl+,)"),
            MenuItem::separator("f_sep2"),
            MenuItem::item("quit", "Exit (Alt+F4)"),
        ],
        move |key: Key| match key.as_str() {
            Some("new_playlist") => {
                let _ = s_file.send(AppMessage::PromptNewPlaylist {
                    parent_id: None,
                    parent_name: None,
                });
            }
            Some("import_local") => {
                let _ = s_file.send(AppMessage::PromptImportLocalFiles { playlist_id: None });
            }
            Some("settings") => {
                let _ = s_file.send(AppMessage::OpenSettings);
            }
            Some("quit") => {
                let _ = s_file.send(AppMessage::RequestQuit);
            }
            _ => {}
        },
    );

    let s_view = sender.clone();
    let view_menu = Menu::new(
        [
            MenuItem::item(
                "deck",
                if state.deck_shown {
                    "Hide Beat Grid Deck (Ctrl+E)"
                } else {
                    "Show Beat Grid Deck (Ctrl+E)"
                },
            ),
            MenuItem::item(
                "inspector",
                if state.inspector_shown {
                    "Hide Inspector (Ctrl+Alt+I)"
                } else {
                    "Show Inspector (Ctrl+Alt+I)"
                },
            ),
            MenuItem::item("activity", "Activity (Ctrl+0)"),
        ],
        move |key: Key| match key.as_str() {
            Some("deck") => {
                let _ = s_view.send(AppMessage::ToggleDeck);
            }
            Some("inspector") => {
                let _ = s_view.send(AppMessage::ToggleInspector);
            }
            Some("activity") => {
                let _ = s_view.send(AppMessage::ToggleActivity);
            }
            _ => {}
        },
    );

    let mut lib_items = vec![
        MenuItem::item("reload", "Reload (Ctrl+R)"),
        item_if(
            "select_all",
            "Select All (Ctrl+A)",
            !state.sorted_rows.is_empty(),
        ),
        MenuItem::separator("l_sep1"),
        item_if("shop", "Find Better Copies (Ctrl+Shift+F)", has_sel),
        item_if(
            "analyze",
            "Analyze Beat Grids (PhaseIt)… (Ctrl+Shift+A)",
            has_sel && !analyze_busy,
        ),
        MenuItem::submenu(
            "lock_sub",
            "Analysis Lock",
            [
                item_if("lock", "Lock", has_sel && any_unlocked),
                item_if("unlock", "Unlock", has_sel && any_locked),
            ],
        ),
        item_if("fetch_cover", "Fetch Cover Art…", has_sel && !cover_busy),
        item_if(
            "fetch_missing_covers",
            "Fetch Missing Cover Art…",
            !cover_busy,
        ),
        item_if("copy_art", "Copy Cover Art", single_art_src.is_some()),
        item_if("paste_art", &paste_label, can_paste_art),
    ];
    if state.deck_shown {
        lib_items.push(item_if(
            "undo_deck",
            "Undo Deck Edit (Ctrl+Z)",
            state.deck.can_undo(),
        ));
        lib_items.push(item_if(
            "redo_deck",
            "Redo Deck Edit (Ctrl+Shift+Z)",
            state.deck.can_redo(),
        ));
    }
    lib_items.extend([
        MenuItem::separator("l_sep2"),
        MenuItem::item("import_local", "Import Local Files… (Ctrl+O)"),
        MenuItem::item("auto_relocate", "Auto Relocate Missing Files…"),
        MenuItem::item("import", "Import Downloads…"),
        MenuItem::item("check", "Check Downloads"),
        MenuItem::separator("l_sep3"),
        item_if("move_up", "Move Up (Ctrl+Alt+Up)", can_reorder),
        item_if("move_down", "Move Down (Ctrl+Alt+Down)", can_reorder),
        item_if("move_top", "Move to Top (Ctrl+Alt+Shift+Up)", can_reorder),
        item_if(
            "move_bottom",
            "Move to Bottom (Ctrl+Alt+Shift+Down)",
            can_reorder,
        ),
        MenuItem::separator("l_sep4"),
        MenuItem::item(
            "toggle_replace",
            if state.copy_replace {
                "✓ Replace Existing Cues"
            } else {
                "   Replace Existing Cues"
            },
        ),
        MenuItem::item(
            "toggle_lock_copy",
            if state.copy_lock {
                "✓ Lock After Copying"
            } else {
                "   Lock After Copying"
            },
        ),
        MenuItem::separator("l_sep5"),
        MenuItem::item(
            "toggle_bypass",
            if state.bypass_rekordbox_check {
                "✓ Allow Writes While Rekordbox Is Running"
            } else {
                "   Allow Writes While Rekordbox Is Running"
            },
        ),
    ]);

    let s_lib = sender.clone();
    let copy_replace = state.copy_replace;
    let copy_lock = state.copy_lock;
    let bypass = state.bypass_rekordbox_check;
    let single_art_for_cb = single_art_src.clone();
    let sel_count = state.selection.len();
    let lib_menu = Menu::new(lib_items, move |key: Key| match key.as_str() {
        Some("reload") => {
            let _ = s_lib.send(AppMessage::Reload);
        }
        Some("select_all") => {
            let _ = s_lib.send(AppMessage::SelectAllVisible);
        }
        Some("shop") => {
            let _ = s_lib.send(AppMessage::ShopSelected);
        }
        Some("analyze") => {
            let _ = s_lib.send(AppMessage::AnalyzeSelected(None));
        }
        Some("lock") => {
            let _ = s_lib.send(AppMessage::SetSelectedLocked(true));
        }
        Some("unlock") => {
            let _ = s_lib.send(AppMessage::SetSelectedLocked(false));
        }
        Some("fetch_cover") => {
            let _ = s_lib.send(AppMessage::FetchCoversSelected {
                include_existing: sel_count == 1,
            });
        }
        Some("fetch_missing_covers") => {
            let _ = s_lib.send(AppMessage::FetchMissingCovers);
        }
        Some("copy_art") => {
            if let Some(ref id) = single_art_for_cb {
                let _ = s_lib.send(AppMessage::CopyCoverArtSource(id.clone()));
            }
        }
        Some("paste_art") => {
            let _ = s_lib.send(AppMessage::PasteCoverArt);
        }
        Some("undo_deck") => {
            let _ = s_lib.send(AppMessage::DeckUndo);
        }
        Some("redo_deck") => {
            let _ = s_lib.send(AppMessage::DeckRedo);
        }
        Some("import_local") => {
            let _ = s_lib.send(AppMessage::PromptImportLocalFiles { playlist_id: None });
        }
        Some("auto_relocate") => {
            let _ = s_lib.send(AppMessage::PromptAutoRelocate(Vec::new()));
        }
        Some("import") => {
            let _ = s_lib.send(AppMessage::StartImport);
        }
        Some("check") => {
            let _ = s_lib.send(AppMessage::StartApply);
        }
        Some("move_up") => {
            let _ = s_lib.send(AppMessage::MoveSelectedTracks(MoveDir::Up));
        }
        Some("move_down") => {
            let _ = s_lib.send(AppMessage::MoveSelectedTracks(MoveDir::Down));
        }
        Some("move_top") => {
            let _ = s_lib.send(AppMessage::MoveSelectedTracks(MoveDir::Top));
        }
        Some("move_bottom") => {
            let _ = s_lib.send(AppMessage::MoveSelectedTracks(MoveDir::Bottom));
        }
        Some("toggle_replace") => {
            let _ = s_lib.send(AppMessage::SetCopyOpts {
                replace: !copy_replace,
                lock: copy_lock,
            });
        }
        Some("toggle_lock_copy") => {
            let _ = s_lib.send(AppMessage::SetCopyOpts {
                replace: copy_replace,
                lock: !copy_lock,
            });
        }
        Some("toggle_bypass") => {
            if bypass {
                let _ = s_lib.send(AppMessage::SetBypassRekordbox(false));
            } else {
                let _ = s_lib.send(AppMessage::PromptBypassRekordbox);
            }
        }
        _ => {}
    });

    let s_help = sender;
    let help_menu = Menu::new(
        [
            MenuItem::item("syntax", "Search Syntax… (F1)"),
            MenuItem::separator("h_sep1"),
            MenuItem::item("updates", "Check for Updates…"),
            MenuItem::item("notices", "Acknowledgments…"),
            MenuItem::separator("h_sep2"),
            MenuItem::item("about", "About Rekord Ripper"),
        ],
        move |key: Key| match key.as_str() {
            Some("syntax") => {
                let _ = s_help.send(AppMessage::ShowSearchHelp);
            }
            Some("updates") => {
                let _ = s_help.send(AppMessage::CheckForUpdates);
            }
            Some("notices") => {
                let _ = s_help.send(AppMessage::OpenAcknowledgments);
            }
            Some("about") => {
                let _ = s_help.send(AppMessage::ShowAbout);
            }
            _ => {}
        },
    );

    MenuBar::new()
        .items([
            MenuBarItem::new().title("File").menu(file_menu),
            MenuBarItem::new().title("View").menu(view_menu),
            MenuBarItem::new().title("Library").menu(lib_menu),
            MenuBarItem::new().title("Help").menu(help_menu),
        ])
        .into()
}

fn item_if(key: &'static str, label: &str, enabled: bool) -> MenuItem {
    if enabled {
        MenuItem::item(key, label)
    } else {
        MenuItem::disabled(key, label)
    }
}

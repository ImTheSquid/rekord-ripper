//! Left navigation sidebar: Smart Collections with counts, Discovery with
//! Wanted badge, and hierarchical Rekordbox Playlists & Folders with context
//! menus and drag-drop targets.

use rekord_ripper::playlists::PlaylistNode;
use rekord_ripper::session::collections::Collection;
use windows_reactor::*;

use crate::messages::AppMessage;
use crate::state::{AppScope, AppState, MoveDir};
use crate::ui::{ACCENT_BLUE, BG_SELECTION, BG_SURFACE, BORDER_SUBTLE, TEXT_MUTED};

pub fn build_sidebar(state: &AppState, sender: LocalSender<AppMessage>) -> View {
    let mut children: Vec<View> = Vec::new();

    // Library section header
    children.push(
        TextBlock::new()
            .text("LIBRARY")
            .font_size(11.0)
            .foreground(Brush::Solid(TEXT_MUTED))
            .margin(Thickness::new(10.0, 8.0, 10.0, 4.0))
            .into(),
    );

    // Smart collections
    for &(col, count) in &state.collections {
        let selected = state.scope == AppScope::Collection(col);
        let s = sender.clone();
        let icon = match col {
            Collection::Library => "♫",
            Collection::NeedsUpgrade => "↑",
            Collection::Unanalysed => "◇",
            Collection::Missing => "!",
            Collection::SuggestedTransfers => "⇄",
        };
        children.push(sidebar_item(
            format!("{icon}  {}", col.title()),
            Some(format!("{count}")),
            0,
            selected,
            move || {
                let _ = s.send(AppMessage::SelectScope(AppScope::Collection(col)));
            },
        ));
    }

    // Discovery row
    {
        let selected = state.scope == AppScope::Discovery;
        let badge = state
            .discovery
            .configured
            .then(|| format!("{}", state.discovery_wanted_count()));
        let s = sender.clone();
        children.push(sidebar_item(
            "◎  Discovery".into(),
            badge,
            0,
            selected,
            move || {
                let _ = s.send(AppMessage::SelectScope(AppScope::Discovery));
            },
        ));
    }

    // Playlists header + New Playlist button
    {
        let s_new = sender.clone();
        let s_ctx = sender.clone();
        let header = Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .margin(Thickness::new(10.0, 14.0, 6.0, 4.0))
            .children((
                TextBlock::new()
                    .text("PLAYLISTS")
                    .font_size(11.0)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(0),
                Button::new()
                    .content("+")
                    .padding(Thickness::xy(6.0, 1.0))
                    .grid_column(1)
                    .on_click(move || {
                        let _ = s_new.send(AppMessage::PromptNewPlaylist {
                            parent_id: None,
                            parent_name: None,
                        });
                    })
                    .tooltip("New Playlist…"),
            ))
            .menu(Menu::new(
                [MenuItem::item("new_pl", "New Playlist…")],
                move |_| {
                    let _ = s_ctx.send(AppMessage::PromptNewPlaylist {
                        parent_id: None,
                        parent_name: None,
                    });
                },
            ));
        children.push(header);
    }

    // Recursive playlist tree (flat depth-first with collapsible folders)
    append_playlist_branch(state, None, 0, &sender, &mut children);

    let list = Border::new()
        .padding(Thickness::new(4.0, 4.0, 4.0, 12.0))
        .content(
            StackPanel::new()
                .orientation(Orientation::Vertical)
                .spacing(2.0)
                .children(children),
        );

    Border::new()
        .background(Brush::Solid(BG_SURFACE))
        .border_brush(Brush::Solid(BORDER_SUBTLE))
        .border_thickness(Thickness::new(0.0, 0.0, 1.0, 0.0))
        .content(ScrollViewer::new().content(list))
        .into()
}

fn append_playlist_branch(
    state: &AppState,
    parent_id: Option<&str>,
    depth: usize,
    sender: &LocalSender<AppMessage>,
    out: &mut Vec<View>,
) {
    let siblings = state.playlist_siblings(parent_id);
    for (idx, node) in siblings.iter().enumerate() {
        let can_up = idx > 0;
        let can_down = idx + 1 < siblings.len();
        out.push(playlist_row(
            state,
            node,
            depth,
            can_up,
            can_down,
            sender.clone(),
        ));
        if node.folder && !state.collapsed_folders.contains(&node.id) {
            append_playlist_branch(state, Some(&node.id), depth + 1, sender, out);
        }
    }
}

fn playlist_row(
    state: &AppState,
    node: &PlaylistNode,
    depth: usize,
    can_up: bool,
    can_down: bool,
    sender: LocalSender<AppMessage>,
) -> View {
    let selected = state.scope == AppScope::Playlist(node.id.clone());
    let collapsed = state.collapsed_folders.contains(&node.id);
    let editable = !node.folder && !node.smart;
    let folders = state.target_folders_for(node);

    let icon = if node.folder {
        if collapsed { "▸ 📁" } else { "▾ 📂" }
    } else if node.smart {
        "⚙"
    } else {
        "≡"
    };

    let id_sel = node.id.clone();
    let id_tog = node.id.clone();
    let is_folder = node.folder;
    let s_click = sender.clone();

    let indent = 8.0 + (depth as f64) * 14.0;
    let label_row = StackPanel::new()
        .orientation(Orientation::Horizontal)
        .spacing(6.0)
        .children((
            TextBlock::new()
                .text(icon)
                .font_size(12.0)
                .foreground(Brush::Solid(if selected {
                    ACCENT_BLUE
                } else {
                    TEXT_MUTED
                })),
            TextBlock::new()
                .text(&node.name)
                .font_size(13.0)
                .text_trimming(TextTrimming::CharacterEllipsis),
        ));

    // Context menu matching SidebarView.swift
    let mut items = Vec::new();
    if node.folder {
        items.push(MenuItem::item(
            "new_in",
            format!("New Playlist in \"{}\"…", node.name),
        ));
    } else if editable {
        items.push(MenuItem::item(
            "import_in",
            format!("Import Local Files into \"{}\"…", node.name),
        ));
    }
    items.push(MenuItem::item(
        "rename",
        if node.folder {
            "Rename Folder…"
        } else {
            "Rename Playlist…"
        },
    ));
    items.push(MenuItem::separator("p_sep0"));
    items.push(if can_up {
        MenuItem::item("up", "Move Up")
    } else {
        MenuItem::disabled("up", "Move Up")
    });
    items.push(if can_down {
        MenuItem::item("down", "Move Down")
    } else {
        MenuItem::disabled("down", "Move Down")
    });
    items.push(if can_up {
        MenuItem::item("top", "Move to Top")
    } else {
        MenuItem::disabled("top", "Move to Top")
    });
    items.push(if can_down {
        MenuItem::item("bottom", "Move to Bottom")
    } else {
        MenuItem::disabled("bottom", "Move to Bottom")
    });

    if node.parent.is_some() || !folders.is_empty() {
        items.push(MenuItem::separator("p_sep1"));
        if node.parent.is_some() {
            items.push(MenuItem::item("to_root", "Move to Top Level"));
        }
        if !folders.is_empty() {
            let sub: Vec<MenuItem> = folders
                .iter()
                .map(|(fid, path)| MenuItem::item(format!("move:{fid}"), path.as_str()))
                .collect();
            items.push(MenuItem::submenu("move_sub", "Move to Folder", sub));
        }
    }
    if editable {
        items.push(MenuItem::separator("p_sep2"));
        items.push(MenuItem::item("delete", "Delete Playlist…"));
    }

    let id_ctx = node.id.clone();
    let name_ctx = node.name.clone();
    let s_ctx = sender.clone();
    let ctx_menu = Menu::new(items, move |key: Key| {
        let Some(k) = key.as_str() else { return };
        if let Some(target_folder) = k.strip_prefix("move:") {
            let _ = s_ctx.send(AppMessage::MovePlaylistTo {
                id: id_ctx.clone(),
                parent: Some(target_folder.to_owned()),
            });
            return;
        }
        match k {
            "new_in" => {
                let _ = s_ctx.send(AppMessage::PromptNewPlaylist {
                    parent_id: Some(id_ctx.clone()),
                    parent_name: Some(name_ctx.clone()),
                });
            }
            "import_in" => {
                let _ = s_ctx.send(AppMessage::PromptImportLocalFiles {
                    playlist_id: Some(id_ctx.clone()),
                });
            }
            "rename" => {
                let _ = s_ctx.send(AppMessage::PromptRenamePlaylist {
                    id: id_ctx.clone(),
                    current_name: name_ctx.clone(),
                    is_folder,
                });
            }
            "up" => {
                let _ = s_ctx.send(AppMessage::MovePlaylistDir {
                    id: id_ctx.clone(),
                    dir: MoveDir::Up,
                });
            }
            "down" => {
                let _ = s_ctx.send(AppMessage::MovePlaylistDir {
                    id: id_ctx.clone(),
                    dir: MoveDir::Down,
                });
            }
            "top" => {
                let _ = s_ctx.send(AppMessage::MovePlaylistDir {
                    id: id_ctx.clone(),
                    dir: MoveDir::Top,
                });
            }
            "bottom" => {
                let _ = s_ctx.send(AppMessage::MovePlaylistDir {
                    id: id_ctx.clone(),
                    dir: MoveDir::Bottom,
                });
            }
            "to_root" => {
                let _ = s_ctx.send(AppMessage::MovePlaylistTo {
                    id: id_ctx.clone(),
                    parent: None,
                });
            }
            "delete" => {
                let _ = s_ctx.send(AppMessage::PromptDeletePlaylist {
                    id: id_ctx.clone(),
                    name: name_ctx.clone(),
                });
            }
            _ => {}
        }
    });

    let mut border = Border::new()
        .padding(Thickness::new(indent, 5.0, 8.0, 5.0))
        .corner_radius(4.0)
        .background(if selected {
            Brush::Solid(BG_SELECTION)
        } else {
            Brush::Solid(Color::argb(0, 0, 0, 0))
        })
        .on_pointer_pressed(move |p: PointerEventInfo| {
            if p.is_left_button_pressed {
                if is_folder && p.x < 28.0 + indent {
                    let _ = s_click.send(AppMessage::ToggleFolder(id_tog.clone()));
                } else {
                    let _ =
                        s_click.send(AppMessage::SelectScope(AppScope::Playlist(id_sel.clone())));
                }
            }
        })
        .content(label_row);

    if editable {
        let pid_drop = node.id.clone();
        let s_drop = sender;
        border = border
            .drop_policy(
                DragDropPolicy::new()
                    .text(DragDropAction::new(DragDropOperation::Copy).caption("Add to playlist")),
            )
            .on_drop(move |data: DroppedData| {
                if let DroppedData::Text(text) = data {
                    let ids: Vec<String> = text
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if !ids.is_empty() {
                        let _ = s_drop.send(AppMessage::DropTracksOnPlaylist {
                            playlist_id: pid_drop.clone(),
                            track_ids: ids,
                        });
                    }
                }
            });
    }

    border.menu(ctx_menu)
}

fn sidebar_item(
    label: String,
    badge: Option<String>,
    depth: usize,
    selected: bool,
    on_click: impl Fn() + 'static,
) -> View {
    let indent = 10.0 + (depth as f64) * 14.0;
    let content: View = if let Some(b) = badge {
        Grid::new()
            .columns([GridLength::Star(1.0), GridLength::Auto])
            .children((
                TextBlock::new()
                    .text(label)
                    .font_size(13.0)
                    .text_trimming(TextTrimming::CharacterEllipsis)
                    .grid_column(0),
                TextBlock::new()
                    .text(b)
                    .font_size(11.5)
                    .foreground(Brush::Solid(TEXT_MUTED))
                    .vertical_alignment(VerticalAlignment::Center)
                    .grid_column(1),
            ))
            .into()
    } else {
        TextBlock::new()
            .text(label)
            .font_size(13.0)
            .text_trimming(TextTrimming::CharacterEllipsis)
            .into()
    };

    Border::new()
        .padding(Thickness::new(indent, 6.0, 10.0, 6.0))
        .corner_radius(4.0)
        .background(if selected {
            Brush::Solid(BG_SELECTION)
        } else {
            Brush::Solid(Color::argb(0, 0, 0, 0))
        })
        .on_pointer_pressed(move |p: PointerEventInfo| {
            if p.is_left_button_pressed {
                on_click();
            }
        })
        .content(content)
        .into()
}

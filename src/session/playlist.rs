//! Playlist edits from a frontend: applied at once, each with an undo.
//!
//! Unlike the other writes there is no confirmation. An edit touches no track
//! data and its undo is one step away. The rekordbox gate still applies, and
//! the session's first edit backs up master.db.

use crate::playlist_edit::{self, Dest, Edit, Plan};

use super::{NoticeAction, Session};

/// Applied edits' inverses, oldest first.
#[derive(Default)]
pub struct UndoStack {
    next: u64,
    entries: Vec<(u64, Edit)>,
}

impl UndoStack {
    fn push(&mut self, inverse: Edit) -> u64 {
        self.next += 1;
        self.entries.push((self.next, inverse));
        self.next
    }

    /// The inverse for `token`, when no later edit touched its playlist. Undoing
    /// newest first per playlist means every inverse meets the rows it was
    /// worked out against.
    fn get(&self, token: u64) -> Result<&Edit, &'static str> {
        let Some(i) = self.entries.iter().position(|(t, _)| *t == token) else {
            return Err("Already undone.");
        };
        let edit = &self.entries[i].1;
        if self.entries[i + 1..]
            .iter()
            .any(|(_, later)| later.playlist() == edit.playlist())
        {
            return Err("Undo newer edits to this playlist first.");
        }
        Ok(edit)
    }

    fn remove(&mut self, token: u64) {
        self.entries.retain(|(t, _)| *t != token);
    }
}

impl Session {
    /// Add tracks before `before`'s first entry, or at the end. True when
    /// something was written.
    pub fn add_to_playlist(
        &mut self,
        playlist: &str,
        tracks: Vec<String>,
        before: Option<String>,
    ) -> bool {
        self.edit_playlist(Edit::Insert {
            playlist: playlist.to_string(),
            tracks,
            before,
        })
    }

    pub fn remove_from_playlist(&mut self, playlist: &str, tracks: Vec<String>) -> bool {
        self.edit_playlist(Edit::Remove {
            playlist: playlist.to_string(),
            tracks,
        })
    }

    /// Move tracks, in their playlist order, before `before`'s first entry or
    /// to the end.
    pub fn move_in_playlist(
        &mut self,
        playlist: &str,
        tracks: Vec<String>,
        before: Option<String>,
    ) -> bool {
        match playlist_edit::plan_move(&self.db, playlist, &tracks, Dest::Before(before.as_deref()))
        {
            Ok(edit) => self.edit_playlist(edit),
            Err(e) => {
                self.status.err(format!("{e:#}"));
                false
            }
        }
    }

    /// The new playlist's ID, when it was created.
    pub fn create_playlist(&mut self, name: &str, parent: Option<String>) -> Option<String> {
        let edit = Edit::Create {
            name: name.to_string(),
            parent,
        };
        let plan = self.write_playlist(&edit)?;
        let token = self.undo.push(plan.inverse.clone());
        self.status.act(NoticeAction::UndoPlaylistEdit { token });
        plan.created
    }

    /// Delete a playlist and its entries. The tracks stay in the library.
    pub fn delete_playlist(&mut self, playlist: &str) -> bool {
        self.edit_playlist(Edit::Discard {
            playlist: playlist.to_string(),
            uuid: None,
        })
    }

    /// Reorder a playlist or folder among siblings, or move it into/out of a folder.
    pub fn move_playlist(
        &mut self,
        playlist: &str,
        parent: Option<String>,
        before: Option<String>,
    ) -> bool {
        self.edit_playlist(Edit::MovePlaylist {
            playlist: playlist.to_string(),
            parent,
            before,
        })
    }

    /// Rename a playlist or folder in place.
    pub fn rename_playlist(&mut self, playlist: &str, name: &str) -> bool {
        self.edit_playlist(Edit::RenamePlaylist {
            playlist: playlist.to_string(),
            name: name.to_string(),
        })
    }

    pub fn undo_playlist_edit(&mut self, token: u64) -> bool {
        let inverse = match self.undo.get(token) {
            Ok(edit) => edit.clone(),
            Err(why) => {
                self.status.warn(why);
                return false;
            }
        };
        if self.write_playlist(&inverse).is_none() {
            return false;
        }
        self.undo.remove(token);
        true
    }

    fn edit_playlist(&mut self, edit: Edit) -> bool {
        let Some(plan) = self.write_playlist(&edit) else {
            return false;
        };
        if plan.is_noop() {
            return false;
        }
        let token = self.undo.push(plan.inverse);
        self.status.act(NoticeAction::UndoPlaylistEdit { token });
        true
    }

    /// Gate, back up once, apply, and refresh what `p:` sees. `None` when
    /// refused or failed, with the reason on the status line.
    fn write_playlist(&mut self, edit: &Edit) -> Option<Plan> {
        if !self.preflight() {
            return None;
        }
        if let Err(e) = self.ensure_session_backup() {
            self.status.err(format!("Backup failed: {e:#}"));
            return None;
        }
        let plan = match playlist_edit::apply(&self.db, edit) {
            Ok(plan) => plan,
            Err(e) => {
                self.status.err(format!("{e:#}"));
                return None;
            }
        };
        if plan.is_noop() {
            self.status.info(plan.summary.clone());
            return Some(plan);
        }
        self.status.ok(plan.summary.clone());
        if let Some(why) = &plan.xml_failed {
            self.status.warn(format!(
                "Saved to master.db, but {} update failed: {why}",
                crate::playlist_xml::FILE
            ));
        }
        if let Err(e) = self.refresh_playlists() {
            self.status
                .warn(format!("Saved, but playlist reload failed: {e:#}"));
        }
        Some(plan)
    }

    /// Re-read playlist membership into the rows, which is all an edit changes.
    fn refresh_playlists(&mut self) -> anyhow::Result<()> {
        let mut blobs = crate::playlists::blobs_by_track(&self.db)?;
        for row in &mut self.rows {
            row.playlist_blob = blobs.remove(&row.id).unwrap_or_default();
        }
        self.playlist_members_cache.borrow_mut().clear();
        self.playlists_revision += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit_of(playlist: &str) -> Edit {
        Edit::Remove {
            playlist: playlist.into(),
            tracks: vec!["t".into()],
        }
    }

    #[test]
    fn only_the_newest_edit_to_a_playlist_can_be_undone() {
        let mut stack = UndoStack::default();
        let a1 = stack.push(edit_of("a"));
        let b1 = stack.push(edit_of("b"));
        let a2 = stack.push(edit_of("a"));
        assert!(stack.get(a1).is_err(), "a2 is newer");
        assert!(
            stack.get(b1).is_ok(),
            "another playlist's edit is independent"
        );
        assert!(stack.get(a2).is_ok());
        stack.remove(a2);
        assert!(stack.get(a1).is_ok());
        stack.remove(a1);
        assert!(stack.get(a1).is_err(), "undone once");
    }

    #[test]
    fn a_created_playlist_is_deleted_only_after_its_own_edits_are_undone() {
        let mut stack = UndoStack::default();
        let made = stack.push(Edit::Delete {
            playlist: "new".into(),
            uuid: "u".into(),
        });
        let added = stack.push(edit_of("new"));
        assert!(stack.get(made).is_err());
        stack.remove(added);
        assert!(stack.get(made).is_ok());
    }
}

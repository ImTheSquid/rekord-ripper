//! `masterPlaylists6.xml`, which rekordbox keeps beside `master.db`.
//!
//! Measured on rekordbox 7.2.10: creating a playlist appends a node before
//! `</PLAYLISTS>`, its `Id` and `ParentId` in hex (`0` at the top level) and
//! `Timestamp` in ms since the epoch. Adding, removing or reordering tracks
//! sets that node's `Timestamp` to the time of the edit. Deleting a playlist
//! leaves its node. The file uses CRLF line endings.
//!
//! Edited as text, line by line, so every other byte stays as rekordbox wrote it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

pub const FILE: &str = "masterPlaylists6.xml";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// A new playlist; `parent` is `None` at the top level.
    Add { id: String, parent: Option<String> },
    /// The playlist's tracks changed.
    Touch { id: String },
    /// The playlist moved to a different parent folder (`None` = top level).
    Reparent { id: String, parent: Option<String> },
}

pub fn path(app_dir: &Path) -> PathBuf {
    app_dir.join(FILE)
}

/// rekordbox's hex form of a decimal `djmdPlaylist.ID`.
fn hex(id: &str) -> Result<String> {
    let n: u64 = id
        .parse()
        .map_err(|_| anyhow!("playlist ID {id:?} is not a number"))?;
    Ok(format!("{n:X}"))
}

/// Apply `change` to the text of the file. `None` when it changes nothing:
/// a touched playlist with no node, as 15 of 75 real playlists have.
pub fn edit(text: &str, change: &Change, now_ms: i64) -> Result<Option<String>> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = text.split(eol).map(str::to_string).collect();
    match change {
        Change::Add { id, parent } => {
            let parent = match parent {
                Some(p) => hex(p)?,
                None => "0".into(),
            };
            let at = lines
                .iter()
                .position(|l| l.trim() == "</PLAYLISTS>")
                .ok_or_else(|| anyhow!("{FILE} has no </PLAYLISTS>"))?;
            lines.insert(
                at,
                format!(
                    "    <NODE Id=\"{}\" ParentId=\"{parent}\" Attribute=\"0\" Timestamp=\"{now_ms}\" \
                     Lib_Type=\"0\" CheckType=\"0\"/>",
                    hex(id)?
                ),
            );
        }
        Change::Touch { id } => {
            let marker = format!("<NODE Id=\"{}\" ", hex(id)?);
            let Some(line) = lines
                .iter_mut()
                .find(|l| l.trim_start().starts_with(&marker))
            else {
                return Ok(None);
            };
            let start = line
                .find("Timestamp=\"")
                .ok_or_else(|| anyhow!("{FILE}: node {id} has no Timestamp"))?
                + "Timestamp=\"".len();
            let end = start
                + line[start..]
                    .find('"')
                    .ok_or_else(|| anyhow!("{FILE}: node {id}'s Timestamp is not closed"))?;
            line.replace_range(start..end, &now_ms.to_string());
        }
        Change::Reparent { id, parent } => {
            let marker = format!("<NODE Id=\"{}\" ", hex(id)?);
            let Some(line) = lines
                .iter_mut()
                .find(|l| l.trim_start().starts_with(&marker))
            else {
                return Ok(None);
            };
            let new_parent = match parent {
                Some(p) => hex(p)?,
                None => "0".into(),
            };
            let p_start = line
                .find("ParentId=\"")
                .ok_or_else(|| anyhow!("{FILE}: node {id} has no ParentId"))?
                + "ParentId=\"".len();
            let p_end = p_start
                + line[p_start..]
                    .find('"')
                    .ok_or_else(|| anyhow!("{FILE}: node {id}'s ParentId is not closed"))?;
            line.replace_range(p_start..p_end, &new_parent);

            if let Some(ts_pos) = line.find("Timestamp=\"") {
                let t_start = ts_pos + "Timestamp=\"".len();
                if let Some(rel_end) = line[t_start..].find('"') {
                    line.replace_range(t_start..t_start + rel_end, &now_ms.to_string());
                }
            }
        }
    }
    Ok(Some(lines.join(eol)))
}

/// Apply `change` to the file in `app_dir`, through a temporary file and a
/// rename. False when there was nothing to change.
pub fn apply(app_dir: &Path, change: &Change, now_ms: i64) -> Result<bool> {
    let path = path(app_dir);
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let Some(new) = edit(&text, change, now_ms)? else {
        return Ok(false);
    };
    let tmp = path.with_extension("xml.rekord-ripper");
    std::fs::write(&tmp, new).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n\r\n<MASTER_PLAYLIST Version=\"3.0.0\" AutomaticSync=\"0\">\r\n  <PLAYLISTS>\r\n    <NODE Id=\"30D40\" ParentId=\"0\" Attribute=\"1\" Timestamp=\"1\" Lib_Type=\"0\" CheckType=\"0\"/>\r\n    <NODE Id=\"BB84E175\" ParentId=\"30D40\" Attribute=\"0\" Timestamp=\"2\" Lib_Type=\"0\" CheckType=\"0\"/>\r\n  </PLAYLISTS>\r\n</MASTER_PLAYLIST>\r\n";

    #[test]
    fn a_new_playlist_is_appended_in_rekordboxs_own_form() {
        let out = edit(
            XML,
            &Change::Add {
                id: "3146047861".into(),
                parent: Some("200000".into()),
            },
            1796065928002,
        )
        .unwrap()
        .unwrap();
        let want = XML.replace(
            "  </PLAYLISTS>",
            "    <NODE Id=\"BB84E175\" ParentId=\"30D40\" Attribute=\"0\" Timestamp=\"1796065928002\" \
             Lib_Type=\"0\" CheckType=\"0\"/>\r\n  </PLAYLISTS>",
        );
        assert_eq!(out, want, "only the new line is added, CRLF kept");
        let top = edit(
            XML,
            &Change::Add {
                id: "1".into(),
                parent: None,
            },
            5,
        )
        .unwrap()
        .unwrap();
        assert!(top.contains("<NODE Id=\"1\" ParentId=\"0\" Attribute=\"0\" Timestamp=\"5\""));
    }

    #[test]
    fn touching_changes_only_that_nodes_timestamp() {
        let out = edit(
            XML,
            &Change::Touch {
                id: "200000".into(),
            },
            99,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            XML.replace(
                "Attribute=\"1\" Timestamp=\"1\"",
                "Attribute=\"1\" Timestamp=\"99\""
            )
        );
    }

    #[test]
    fn a_playlist_without_a_node_is_left_alone() {
        assert_eq!(
            edit(XML, &Change::Touch { id: "12".into() }, 99).unwrap(),
            None
        );
    }

    #[test]
    fn the_file_is_replaced_whole() {
        let dir = std::env::temp_dir().join(format!("rr-xml-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(path(&dir), XML).unwrap();
        assert!(
            apply(
                &dir,
                &Change::Touch {
                    id: "3146047861".into()
                },
                7
            )
            .unwrap()
        );
        let text = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(
            text.contains("Id=\"BB84E175\" ParentId=\"30D40\" Attribute=\"0\" Timestamp=\"7\"")
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file is left"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

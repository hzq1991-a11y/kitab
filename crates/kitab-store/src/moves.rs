// SPDX-License-Identifier: AGPL-3.0-or-later

//! Copies of the database for a backup, and folders that moved (GitHub #40):
//! after a restore on a new computer, or a drive with a new letter, the
//! documents of a folder all follow it at once.

use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::documents::{DocumentId, path_str};
use crate::{Error, Result, Store};

impl Store {
    /// Write a consistent copy of the whole database to `to` (which must not
    /// exist yet), while it stays open and in use. The copy is compacted and
    /// holds no write-ahead log of its own.
    pub fn backup_into(&self, to: &Path) -> Result<()> {
        if to.exists() {
            return Err(Error::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the backup copy already exists",
            )));
        }
        self.conn.execute("VACUUM INTO ?1", [path_str(to)?])?;
        Ok(())
    }

    /// Every document whose file is under `folder`.
    pub fn documents_under(&self, folder: &Path) -> Result<Vec<(DocumentId, PathBuf)>> {
        let mut stmt = self.conn.prepare_cached("SELECT id, path FROM documents")?;
        let rows = stmt.query_map([], |r| {
            Ok((DocumentId(r.get(0)?), PathBuf::from(r.get::<_, String>(1)?)))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, path) = row?;
            if path.starts_with(folder) {
                out.push((id, path));
            }
        }
        Ok(out)
    }

    /// Move documents to new paths, in one go. A document whose new path is
    /// already another document's stays where it was. Returns how many
    /// moved.
    pub fn move_documents(&mut self, moves: &[(DocumentId, PathBuf)]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut moved = 0;
        {
            let mut taken =
                tx.prepare_cached("SELECT id FROM documents WHERE path = ?1 AND id != ?2")?;
            let mut update = tx.prepare_cached(
                "UPDATE OR IGNORE documents SET path = ?1, missing = 0 WHERE id = ?2",
            )?;
            for (id, to) in moves {
                let to = path_str(to)?;
                if taken.exists(params![to, id.0])? {
                    continue;
                }
                moved += update.execute(params![to, id.0])?;
            }
        }
        tx.commit()?;
        Ok(moved)
    }

    /// `from` moved to `to`: every document under it follows, and so do the
    /// watched folders and the folders collections follow. Used on a
    /// restored backup, where the files aren't looked at. Returns how many
    /// documents moved.
    pub fn move_folder(&mut self, from: &Path, to: &Path) -> Result<usize> {
        let moves: Vec<(DocumentId, PathBuf)> = self
            .documents_under(from)?
            .into_iter()
            .filter_map(|(id, p)| Some((id, to.join(p.strip_prefix(from).ok()?))))
            .collect();
        let moved = self.move_documents(&moves)?;
        self.move_folder_refs(from, to)?;
        Ok(moved)
    }

    /// The watched folders and the folders collections follow that are
    /// `from` or under it now point under `to`.
    pub fn move_folder_refs(&mut self, from: &Path, to: &Path) -> Result<()> {
        let tx = self.conn.transaction()?;
        for (table, key) in [
            ("watched_folders", None),
            ("collection_folders", Some("collection_id")),
        ] {
            let rows: Vec<(Option<i64>, String)> = {
                let sql = match key {
                    Some(k) => format!("SELECT {k}, path FROM {table}"),
                    None => format!("SELECT NULL, path FROM {table}"),
                };
                let mut stmt = tx.prepare(&sql)?;
                let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            for (owner, path) in rows {
                let Ok(rest) = Path::new(&path).strip_prefix(from) else {
                    continue;
                };
                let new = to.join(rest);
                let new = path_str(&new)?;
                match owner {
                    Some(c) => tx.execute(
                        "UPDATE OR IGNORE collection_folders SET path = ?1
                         WHERE collection_id = ?2 AND path = ?3",
                        params![new, c, path],
                    )?,
                    None => tx.execute(
                        "UPDATE OR IGNORE watched_folders SET path = ?1 WHERE path = ?2",
                        params![new, path],
                    )?,
                };
            }
        }
        tx.commit()?;
        Ok(())
    }
}

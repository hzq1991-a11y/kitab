-- SPDX-License-Identifier: AGPL-3.0-or-later
-- Collections that follow folders (GitHub #38): a collection made from a
-- folder (or with a folder added to it) keeps in step with it. New files in
-- the folder join the collection; files gone from it leave the collection
-- (never the library, never the disk).

CREATE TABLE collection_folders (
    collection_id INTEGER NOT NULL REFERENCES collections (id) ON DELETE CASCADE,
    path          TEXT    NOT NULL,
    added_at      INTEGER NOT NULL,
    PRIMARY KEY (collection_id, path)
) WITHOUT ROWID;

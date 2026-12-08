//! Transactional incremental SQLite storage. Every command persists only changed
//! objects, with WAL/FULL durability. The UI never performs disk writes.
mod binary;
mod intern;
pub mod recovery;
use folio_document::*;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
};
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Storage: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("Invalid stored data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("File system: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Invalid(String),
}
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PageHeader {
    #[serde(default)]
    pub ink_text: Vec<InkText>,
    pub id: Id,
    pub properties: PageProperties,
    pub position: usize,
    pub revision: u64,
    pub order: Vec<Id>,
    pub groups: Vec<InkGroup>,
    pub text: String,
}
#[derive(Clone, Debug)]
pub struct ObjectWrite {
    pub page: Id,
    pub id: Id,
    pub value: Option<Arc<Object>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JournalEvent {
    Replace(History),
    Execute(Command),
    Undo,
    Redo,
}
#[derive(Clone, Debug)]
pub struct Delta {
    pub metadata: NoteMetadata,
    pub pages: Vec<PageHeader>,
    pub objects: Vec<ObjectWrite>,
    pub authoritative: bool,
    /// Only structural/full snapshots reconcile the complete page identity set.
    pub page_structure_changed: bool,
    pub page_ids: Vec<Id>,
    pub metadata_changed: bool,
    pub journal: Vec<JournalEvent>,
}
impl Delta {
    pub fn metadata_only(doc: &Document) -> Self {
        Self {
            authoritative: false,
            page_structure_changed: false,
            page_ids: vec![],
            metadata_changed: false,
            journal: vec![],
            metadata: doc.metadata.clone(),
            pages: vec![],
            objects: vec![],
        }
    }
    pub fn full(doc: &Document) -> Self {
        let mut delta = Self::from_document(
            doc,
            doc.pages
                .iter()
                .flat_map(|p| {
                    p.objects.values().map(|o| ObjectWrite {
                        page: p.id,
                        id: o.id(),
                        value: Some(o.clone()),
                    })
                })
                .collect(),
        );
        delta.authoritative = true;
        delta
    }
    pub fn from_document(doc: &Document, objects: Vec<ObjectWrite>) -> Self {
        Self {
            authoritative: false,
            page_structure_changed: true,
            page_ids: doc.pages.iter().map(|p| p.id).collect(),
            metadata_changed: true,
            journal: vec![],
            metadata: doc.metadata.clone(),
            pages: doc
                .pages
                .iter()
                .enumerate()
                .map(|(position, p)| PageHeader {
                    ink_text: p.ink_text.clone(),
                    id: p.id,
                    properties: p.properties.clone(),
                    position,
                    revision: p.revision,
                    order: p.order.clone(),
                    groups: p.groups.clone(),
                    text: p.text(),
                })
                .collect(),
            objects,
        }
    }
    pub fn command(doc: &Document, cmd: &Command) -> Self {
        Self::command_with_text(doc, cmd, Page::text)
    }
    /// Consumers with command-aware text caches avoid scanning unchanged ink.
    pub fn command_with_text(
        doc: &Document,
        cmd: &Command,
        mut text: impl FnMut(&Page) -> String,
    ) -> Self {
        let mut objects = Vec::new();
        let mut last_page: Option<(Id, Option<(usize, &Page)>)> = None;
        let mut page_index: Option<std::collections::HashMap<Id, (usize, &Page), intern::FxBuildHasher>> = None;
        let mut searched = 0;
        let mut page = |id| -> Option<(usize, &Page)> {
            if let Some((previous, found)) = last_page
                && previous == id
            {
                return found;
            }
            // Cache a repeated page without allocating an index. Build the
            // index only after linear lookups have visited a document's worth
            // of pages, keeping small edits near the start inexpensive.
            let found = if page_index.is_some() || searched >= doc.pages.len() {
                page_index
                    .get_or_insert_with(|| {
                        let mut map = std::collections::HashMap::with_capacity_and_hasher(
                            doc.pages.len(),
                            Default::default(),
                        );
                        for (idx, p) in doc.pages.iter().enumerate() {
                            map.insert(p.id, (idx, p));
                        }
                        map
                    })
                    .get(&id)
                    .copied()
            } else {
                let found = doc.pages.iter().enumerate().find(|(_, page)| page.id == id);
                searched += found.map_or(doc.pages.len(), |(index, _)| index + 1);
                found
            };
            last_page = Some((id, found));
            found
        };
        for c in &cmd.changes {
            match c {
                Change::Object { page: pid, id, .. } => objects.push(ObjectWrite {
                    page: *pid,
                    id: *id,
                    value: page(*pid).and_then(|(_, p)| p.objects.get(id).cloned()),
                }),
                Change::Page { before, after, .. } => {
                    for changed in before.iter().chain(after.iter()) {
                        if let Some((_, p)) = page(changed.id) {
                            for o in p.objects.values() {
                                objects.push(ObjectWrite {
                                    page: p.id,
                                    id: o.id(),
                                    value: Some(o.clone()),
                                });
                            }
                            for &old_id in changed.objects.keys() {
                                if !p.objects.contains_key(&old_id) {
                                    objects.push(ObjectWrite {
                                        page: p.id,
                                        id: old_id,
                                        value: None,
                                    });
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        // A replacement includes before and after snapshots of the same page,
        // and commands can touch one object more than once. Persist its final
        // document value once per (page, id) rather than writing it repeatedly.
        if objects.len() > 1 {
            let mut written: std::collections::HashSet<(Id, Id), intern::FxBuildHasher> =
                std::collections::HashSet::with_capacity_and_hasher(objects.len(), Default::default());
            objects.retain(|write| written.insert((write.page, write.id)));
        }
        let mut touched: std::collections::HashSet<Id, intern::FxBuildHasher> = Default::default();
        for c in &cmd.changes {
            match c {
                Change::Object { page, .. }
                | Change::Properties { page, .. }
                | Change::Groups { page, .. }
                | Change::InkText { page, .. } => {
                    touched.insert(*page);
                }
                _ => {}
            }
        }
        let metadata_changed = cmd
            .changes
            .iter()
            .any(|c| matches!(c, Change::Metadata { .. }));
        let page_structure_changed = cmd.changes.iter().any(|c| matches!(c, Change::Page { .. }));
        let all_pages = cmd.changes.iter().any(|c| {
            matches!(c, Change::Page { .. })
                || matches!(
                    c,
                    Change::Metadata { before, after }
                        if before.trashed != after.trashed && !doc.metadata.trashed
                )
        });
        // Build headers and searchable text only for pages actually changed.
        let mut delta = Self {
            metadata: doc.metadata.clone(),
            pages: vec![],
            objects,
            authoritative: false,
            page_structure_changed,
            page_ids: if page_structure_changed {
                doc.pages.iter().map(|p| p.id).collect()
            } else {
                vec![]
            },
            metadata_changed,
            journal: vec![],
        };
        if !all_pages
            && touched.len() == 1
            && let Some((_, Some((position, p)))) = last_page
            && touched.contains(&p.id)
        {
            // O(1) fast path: single touched page already located in `last_page`.
            delta.pages.push(PageHeader {
                ink_text: p.ink_text.clone(),
                id: p.id,
                properties: p.properties.clone(),
                position,
                revision: p.revision,
                order: p.order.clone(),
                groups: p.groups.clone(),
                text: text(p),
            });
        } else if all_pages || !touched.is_empty() {
            for (position, p) in doc.pages.iter().enumerate() {
                if all_pages || touched.contains(&p.id) {
                    delta.pages.push(PageHeader {
                        ink_text: p.ink_text.clone(),
                        id: p.id,
                        properties: p.properties.clone(),
                        position,
                        revision: p.revision,
                        order: p.order.clone(),
                        groups: p.groups.clone(),
                        text: text(p),
                    });
                    if !all_pages && delta.pages.len() == touched.len() {
                        break;
                    }
                }
            }
        }
        if !page_structure_changed {
            delta.page_ids = delta.pages.iter().map(|p| p.id).collect();
        }
        delta
    }
}
fn execute_cached(
    connection: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<usize> {
    connection.prepare_cached(sql)?.execute(params)
}

pub struct Store {
    pub connection: Connection,
    path: PathBuf,
}

/// Warm the bounded prefix of a large database before SQLite's page-by-page
/// integrity scan. Large buffered reads avoid thousands of small cold reads;
/// SQLite still validates every page, including the WAL, in its own snapshot.
fn read_ahead_for_integrity(path: &Path) {
    use std::io::Read;

    let Ok(file) = std::fs::File::open(path) else {
        return;
    };
    if !file.metadata().is_ok_and(|m| m.len() >= 4 * 1024 * 1024) {
        return;
    }
    let mut file = file.take(64 * 1024 * 1024);
    let mut buffer = vec![0; 1024 * 1024];
    // This is only an I/O hint. SQLite remains responsible for reporting any
    // read error through the normal recovery path.
    while let Ok(count) = file.read(&mut buffer) {
        if count == 0 {
            break;
        }
    }
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(&path)?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL; PRAGMA cache_size=-4000; PRAGMA journal_size_limit=8388608;",
        )?;
        let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version == 0 {
            let _ = conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;");
        }
        if version > 6 {
            return Err(Error::Invalid(format!(
                "Database version {version} is newer than this application"
            )));
        }
        if version < 6 {
            conn.execute_batch("BEGIN IMMEDIATE;
   CREATE TABLE IF NOT EXISTS notes(id TEXT PRIMARY KEY,metadata TEXT NOT NULL);
   CREATE TABLE IF NOT EXISTS pages(id TEXT PRIMARY KEY,note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,position INTEGER NOT NULL,header TEXT NOT NULL);
   CREATE TABLE IF NOT EXISTS objects(id TEXT PRIMARY KEY,page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,data TEXT NOT NULL);
   CREATE INDEX IF NOT EXISTS objects_page ON objects(page_id);
   CREATE INDEX IF NOT EXISTS pages_note_position ON pages(note_id,position);
   CREATE TABLE IF NOT EXISTS drafts(id TEXT PRIMARY KEY,note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE,page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,data TEXT NOT NULL);
   CREATE INDEX IF NOT EXISTS drafts_note ON drafts(note_id);
   CREATE TABLE IF NOT EXISTS history(note_id TEXT NOT NULL REFERENCES notes(id) ON DELETE CASCADE, ordinal INTEGER NOT NULL, command TEXT NOT NULL, applied INTEGER NOT NULL, PRIMARY KEY(note_id,ordinal));
   CREATE TABLE IF NOT EXISTS notebooks(id TEXT PRIMARY KEY,data TEXT NOT NULL);
   CREATE TABLE IF NOT EXISTS settings(key TEXT PRIMARY KEY,data TEXT NOT NULL);
   CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(note_id UNINDEXED,page_id UNINDEXED,title,tags,body,tokenize='unicode61 remove_diacritics 2');
   COMMIT;")?;
        }
        let wal_nonempty = {
            let mut wal = path.as_os_str().to_os_string();
            wal.push("-wal");
            std::fs::metadata(PathBuf::from(wal)).is_ok_and(|m| m.len() > 0)
        };
        if version < 6 || wal_nonempty {
            read_ahead_for_integrity(&path);
            let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
            if check != "ok" {
                return Err(Error::Invalid(format!(
                    "Database integrity check failed: {check}. Recovery snapshots are next to the database."
                )));
            }
        } else {
            // Fast root-page sanity check on cleanly checkpointed current-schema DBs.
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM settings LIMIT 1", [], |r| r.get(0))
                .optional()?;
            let _: Option<i64> = conn
                .query_row("SELECT 1 FROM notes LIMIT 1", [], |r| r.get(0))
                .optional()?;
        }
        if version < 3 {
            // Recognition is retired. Rebuild only the derived search index;
            // keep original objects, legacy group metadata and undo untouched.
            // The version and index change commit together, including on failure.
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM search", [])?;
            {
                let mut pages = tx.prepare(
                    "SELECT p.id,p.note_id,p.header,n.metadata FROM pages p JOIN notes n ON n.id=p.note_id",
                )?;
                let mut page_rows = pages.query([])?;
                let mut objects = tx.prepare("SELECT data FROM objects WHERE page_id=?1")?;
                while let Some(row) = page_rows.next()? {
                    let page = row.get::<_, String>(0)?;
                    let note = row.get::<_, String>(1)?;
                    let header = binary::decode_page_header_ref(row.get_ref(2)?)?;
                    let metadata = row.get::<_, String>(3)?;
                    let metadata: NoteMetadata = serde_json::from_str(&metadata)?;
                    if metadata.trashed {
                        continue;
                    }
                    let mut text = std::collections::HashMap::new();
                    let mut obj_rows = objects.query([&page])?;
                    while let Some(obj_row) = obj_rows.next()? {
                        let object = binary::decode_object_ref(obj_row.get_ref(0)?)?;
                        if !object.searchable_text().is_empty() {
                            text.insert(object.id(), object.searchable_text().to_owned());
                        }
                    }
                    let body = header
                        .order
                        .iter()
                        .filter_map(|id| text.get(id).map(String::as_str))
                        .collect::<Vec<_>>()
                        .join("\n");
                    tx.execute(
                        "INSERT INTO search(note_id,page_id,title,tags,body) VALUES(?1,?2,?3,?4,?5)",
                        params![note, page, metadata.title, metadata.tags.join(" "), body],
                    )?;
                }
            }
            tx.pragma_update(None, "user_version", 3)?;
            tx.commit()?;
        }
        if version < 6 {
            // FTS UNINDEXED columns cannot locate a page without scanning the
            // whole library. Preserve existing FTS rowids in a durable integer
            // primary-key table (ordinary pages.rowid can change on VACUUM).
            let tx = conn.transaction()?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS search_entries(
                id INTEGER PRIMARY KEY,
                page_id TEXT NOT NULL UNIQUE REFERENCES pages(id) ON DELETE CASCADE
            );
            INSERT OR IGNORE INTO search_entries(id,page_id)
                SELECT MIN(s.rowid),p.id FROM search s JOIN pages p ON p.id=s.page_id GROUP BY p.id;
            DELETE FROM search WHERE rowid NOT IN (SELECT id FROM search_entries);",
            )?;
            tx.pragma_update(None, "user_version", 6)?;
            tx.commit()?;
        }
        Ok(Self {
            connection: conn,
            path,
        })
    }
    /// Background reads reuse the schema initialized by the owning controller.
    /// Opening a tab or searching must not request a write lock or scan the
    /// entire database for integrity on each keystroke.
    pub fn open_reader(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let connection = Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.busy_timeout(std::time::Duration::from_secs(3))?;
        let version: i32 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != 6 {
            return Err(Error::Invalid(format!(
                "Database version {version} requires initialization by the application"
            )));
        }
        Ok(Self { connection, path })
    }

    /// Document and undo history must come from the same committed WAL snapshot.
    pub fn load_with_history(&self, id: Id) -> Result<Option<(Document, History)>> {
        let transaction = self.connection.unchecked_transaction()?;
        let result = self
            .load_snapshot(id)?
            .map(|document| {
                self.history_with_document(id, Some(&document))
                    .map(|history| (document, history))
            })
            .transpose()?;
        transaction.commit()?;
        let _ = self.connection.execute_batch("PRAGMA shrink_memory;");
        Ok(result)
    }

    pub fn list_notes(&self) -> Result<Vec<NoteMetadata>> {
        let mut q = self.connection.prepare("SELECT metadata FROM notes")?;
        let rows = q.query_map([], |r| r.get::<_, String>(0))?;
        let mut notes: Vec<NoteMetadata> = Vec::new();
        for row in rows {
            notes.push(serde_json::from_str(&row?)?)
        }
        notes.sort_by_key(|n| std::cmp::Reverse(n.updated_at));
        Ok(notes)
    }
    /// Read just the chosen cover page and page count in one WAL snapshot.
    pub fn library_preview(&self, note: Id, cover: Option<Id>) -> Result<Option<(Page, usize)>> {
        let mut interner = intern::StrokeInterner::default();
        let tx = self.connection.unchecked_transaction()?;
        let note_str = note.to_string();
        let header: Option<PageHeader> = if let Some(cover_id) = cover {
            let mut stmt = tx.prepare_cached(
                "SELECT header FROM pages WHERE note_id=?1 AND id=?2 LIMIT 1",
            )?;
            let mut rows = stmt.query(params![&note_str, cover_id.to_string()])?;
            match rows.next()? {
                Some(row) => Some(binary::decode_page_header_ref(row.get_ref(0)?)?),
                None => None,
            }
        } else {
            None
        };
        let header: Option<PageHeader> = match header {
            Some(header) => Some(header),
            None => {
                let mut stmt = tx.prepare_cached(
                    "SELECT header FROM pages WHERE note_id=?1 ORDER BY position LIMIT 1",
                )?;
                let mut rows = stmt.query([&note_str])?;
                match rows.next()? {
                    Some(row) => Some(binary::decode_page_header_ref(row.get_ref(0)?)?),
                    None => None,
                }
            }
        };
        let Some(header) = header else {
            return Ok(None);
        };
        let count = tx.query_row(
            "SELECT count(*) FROM pages WHERE note_id=?1",
            [&note_str],
            |r| r.get::<_, i64>(0),
        )?;
        let objects = {
            let mut query = tx.prepare_cached("SELECT data FROM objects WHERE page_id=?1")?;
            let mut rows = query.query([header.id.to_string()])?;
            let mut objects = std::collections::BTreeMap::new();
            while let Some(row) = rows.next()? {
                let mut object = binary::decode_object_ref(row.get_ref(0)?)?;
                interner.object(&mut object);
                objects.insert(object.id(), Arc::new(object));
            }
            objects
        };
        let mut order = header.order;
        order.shrink_to_fit();
        let page = Page {
            ink_text: header.ink_text,
            id: header.id,
            properties: header.properties,
            objects,
            order,
            groups: header.groups,
            revision: header.revision,
        };
        tx.commit()?;
        let _ = self.connection.execute_batch("PRAGMA shrink_memory;");
        let mut check = Document::new("preview");
        check.pages = vec![page];
        check.validate().map_err(Error::Invalid)?;
        Ok(check.pages.pop().map(|page| (page, count as usize)))
    }
    pub fn load(&self, id: Id) -> Result<Option<Document>> {
        let transaction = self.connection.unchecked_transaction()?;
        let document = self.load_snapshot(id)?;
        transaction.commit()?;
        Ok(document)
    }
    fn load_snapshot(&self, id: Id) -> Result<Option<Document>> {
        let mut interner = intern::StrokeInterner::default();
        let metadata: Option<String> = self
            .connection
            .query_row(
                "SELECT metadata FROM notes WHERE id=?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(metadata) = metadata else {
            return Ok(None);
        };
        let note_str = id.to_string();
        let mut pages = Vec::new();
        let mut q = self
            .connection
            .prepare_cached("SELECT header FROM pages WHERE note_id=?1 ORDER BY position")?;
        let mut header_rows = q.query([&note_str])?;
        while let Some(row) = header_rows.next()? {
            let mut h = binary::decode_page_header_ref(row.get_ref(0)?)?;
            h.order.shrink_to_fit();
            h.ink_text.shrink_to_fit();
            h.groups.shrink_to_fit();
            pages.push(Page {
                ink_text: h.ink_text,
                id: h.id,
                properties: h.properties,
                objects: std::collections::BTreeMap::new(),
                order: h.order,
                groups: h.groups,
                revision: h.revision,
            });
        }
        pages.shrink_to_fit();
        let page_indices: std::collections::HashMap<Id, usize, intern::FxBuildHasher> = pages
            .iter()
            .enumerate()
            .map(|(index, page)| (page.id, index))
            .collect();
        // Load all objects for the note in a single joined query instead of N+1 per-page queries.
        let mut object_query = self.connection.prepare_cached(
            "SELECT o.page_id, o.data FROM objects o JOIN pages p ON p.id=o.page_id WHERE p.note_id=?1",
        )?;
        let mut obj_rows = object_query.query([&note_str])?;
        let mut last_page_str = String::new();
        let mut last_page_idx: Option<usize> = None;
        while let Some(obj_row) = obj_rows.next()? {
            let page_id_str = obj_row
                .get_ref(0)?
                .as_str()
                .map_err(|_| Error::Invalid("Invalid object page ID".into()))?;
            let idx_opt = if page_id_str == last_page_str {
                last_page_idx
            } else {
                let page_id = Id::parse_str(page_id_str)
                    .map_err(|_| Error::Invalid("Invalid object page ID".into()))?;
                let idx = page_indices.get(&page_id).copied();
                last_page_str.clear();
                last_page_str.push_str(page_id_str);
                last_page_idx = idx;
                idx
            };
            if let Some(idx) = idx_opt {
                let mut o = binary::decode_object_ref(obj_row.get_ref(1)?)?;
                interner.object(&mut o);
                pages[idx].objects.insert(o.id(), Arc::new(o));
            }
        }
        let mut drafts = self
            .connection
            .prepare_cached("SELECT page_id,data FROM drafts WHERE note_id=?1")?;
        let mut draft_rows = drafts.query([&note_str])?;
        while let Some(row) = draft_rows.next()? {
            let page_id = row.get::<_, String>(0)?;
            let mut o = binary::decode_object_ref(row.get_ref(1)?)?;
            interner.object(&mut o);
            let page_id = Id::parse_str(&page_id)
                .map_err(|_| Error::Invalid("Invalid draft page ID".into()))?;
            if let Some(p) = page_indices.get(&page_id).map(|index| &mut pages[*index])
                && !p.objects.contains_key(&o.id())
            {
                p.order.push(o.id());
                p.objects.insert(o.id(), Arc::new(o));
                p.groups.clear();
                p.revision += 1;
            }
        }
        let d = Document {
            version: FORMAT_VERSION,
            metadata: serde_json::from_str(&metadata)?,
            pages,
        };
        d.validate().map_err(Error::Invalid)?;
        Ok(Some(d))
    }
    pub fn save(&mut self, delta: &Delta) -> Result<()> {
        let tx = self.connection.transaction()?;
        // Prevent older apps from silently dropping durable math dependencies.
        if delta.objects.iter().any(|write| {
            write
                .value
                .as_ref()
                .is_some_and(|o| matches!(o.as_ref(), Object::Equation(e) if e.math_link.is_some()))
        }) {
            let version: u32 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version < 4 {
                tx.pragma_update(None, "user_version", 4)?;
            }
        }
        if delta.pages.iter().any(|page| !page.ink_text.is_empty()) || delta.journal.iter().any(|event| matches!(event, JournalEvent::Execute(command) if command.changes.iter().any(|c| matches!(c, Change::InkText { .. })))) {
            let version: u32 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if version < 5 {
                tx.pragma_update(None, "user_version", 5)?;
            }
        }
        let note = delta.metadata.id.to_string();
        execute_cached(
            &tx,
            "INSERT INTO notes VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET metadata=excluded.metadata",
            params![note, serde_json::to_string(&delta.metadata)?],
        )?;
        let page_ids: std::collections::HashSet<Id, intern::FxBuildHasher> =
            delta.page_ids.iter().copied().collect();
        // Ordinary object/property edits cannot delete pages. Reconcile page
        // identities only for structural/full snapshots, avoiding a database
        // scan of every page on every stroke in a long document.
        if delta.page_structure_changed {
            let current = {
                let mut q = tx.prepare_cached("SELECT id FROM pages WHERE note_id=?1")?;
                q.query_map([&note], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?
            };
            for old in current {
                if !Id::parse_str(&old).is_ok_and(|id| page_ids.contains(&id)) {
                    execute_cached(
                        &tx,
                        "DELETE FROM search WHERE rowid=(SELECT id FROM search_entries WHERE page_id=?1)",
                        [&old],
                    )?;
                    execute_cached(&tx, "DELETE FROM pages WHERE id=?1", [old])?;
                }
            }
        }
        let mut page_id_buf = [0u8; 36];
        for p in &delta.pages {
            let pid: &str = p.id.hyphenated().encode_lower(&mut page_id_buf);
            let encoded_header = binary::encode_page_header(p)?;
            execute_cached(
                &tx,
                "INSERT INTO pages VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET position=excluded.position,header=excluded.header",
                params![pid, note, p.position as i64, encoded_header],
            )?;
            execute_cached(
                &tx,
                "INSERT OR IGNORE INTO search_entries(page_id) VALUES(?1)",
                [pid],
            )?;
        }
        if !delta.objects.is_empty() {
            let has_drafts: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM drafts WHERE note_id=?1 LIMIT 1)",
                [&note],
                |r| r.get(0),
            )?;
            let mut obj_id_buf = [0u8; 36];
            let mut cached_page_id: Option<Id> = None;
            let mut cached_page_buf = [0u8; 36];
            let mut cached_page_len = 0usize;
            for o in &delta.objects {
                if !page_ids.contains(&o.page) {
                    continue;
                }
                let oid: &str = o.id.hyphenated().encode_lower(&mut obj_id_buf);
                if has_drafts {
                    execute_cached(&tx, "DELETE FROM drafts WHERE id=?1", [oid])?;
                }
                if cached_page_id != Some(o.page) {
                    cached_page_len = o.page.hyphenated().encode_lower(&mut cached_page_buf).len();
                    cached_page_id = Some(o.page);
                }
                let pid = std::str::from_utf8(&cached_page_buf[..cached_page_len]).unwrap();
                if let Some(value) = &o.value {
                    binary::encode_object_with(value, |encoded| {
                        execute_cached(
                            &tx,
                            "INSERT INTO objects VALUES(?1,?2,?3) ON CONFLICT(id) DO UPDATE SET page_id=excluded.page_id,data=excluded.data",
                            params![oid, pid, encoded],
                        )?;
                        Ok(())
                    })?;
                } else {
                    execute_cached(
                        &tx,
                        "DELETE FROM objects WHERE id=?1 AND page_id=?2",
                        params![oid, pid],
                    )?;
                }
            }
        }
        if delta.authoritative {
            execute_cached(&tx, "DELETE FROM drafts WHERE note_id=?1", [&note])?;
            for page in &delta.pages {
                execute_cached(
                    &tx,
                    "DELETE FROM objects WHERE page_id=?1 AND id NOT IN (SELECT value FROM json_each(?2))",
                    params![page.id.to_string(), serde_json::to_string(&page.order)?],
                )?;
            }
        }
        let tags = delta.metadata.tags.join(" ");
        if delta.metadata.trashed {
            execute_cached(
                &tx,
                "DELETE FROM search WHERE rowid IN (SELECT e.id FROM search_entries e JOIN pages p ON p.id=e.page_id WHERE p.note_id=?1)",
                [&note],
            )?;
        } else {
            if delta.metadata_changed {
                execute_cached(
                    &tx,
                    "UPDATE search SET title=?2,tags=?3 WHERE rowid IN (SELECT e.id FROM search_entries e JOIN pages p ON p.id=e.page_id WHERE p.note_id=?1) AND (title<>?2 OR tags<>?3)",
                    params![note, delta.metadata.title, tags],
                )?;
            }
            for p in &delta.pages {
                // Ink geometry changes usually leave searchable text unchanged.
                // Avoid replacing an identical FTS row and rewriting its tokens.
                execute_cached(
                    &tx,
                    "INSERT OR REPLACE INTO search(rowid,note_id,page_id,title,tags,body) SELECT e.id,?1,?2,?3,?4,?5 FROM search_entries e WHERE e.page_id=?2 AND NOT EXISTS (SELECT 1 FROM search WHERE rowid=e.id AND title=?3 AND tags=?4 AND body=?5)",
                    params![note, p.id.to_string(), delta.metadata.title, tags, p.text],
                )?;
            }
        }
        for event in &delta.journal {
            match event {
                JournalEvent::Replace(history) => {
                    execute_cached(&tx, "DELETE FROM history WHERE note_id=?1", [&note])?;
                    for (index, (command, applied)) in history.entries().enumerate() {
                        let encoded = binary::encode_command(command)?;
                        execute_cached(
                            &tx,
                            "INSERT INTO history VALUES(?1,?2,?3,?4)",
                            params![&note, index as i64, encoded, applied],
                        )?;
                    }
                }
                JournalEvent::Execute(command) => {
                    execute_cached(
                        &tx,
                        "DELETE FROM history WHERE note_id=?1 AND applied=0",
                        [&note],
                    )?;
                    let ordinal: i64 = tx.query_row(
                        "SELECT COALESCE(MAX(ordinal),0)+1 FROM history WHERE note_id=?1",
                        [&note],
                        |r| r.get(0),
                    )?;
                    let encoded = binary::encode_command(command)?;
                    execute_cached(
                        &tx,
                        "INSERT INTO history VALUES(?1,?2,?3,1)",
                        params![note, ordinal, encoded],
                    )?;
                    execute_cached(
                        &tx,
                        "DELETE FROM history WHERE note_id=?1 AND ordinal<=?2",
                        params![note, ordinal - 512],
                    )?;
                }
                JournalEvent::Undo => {
                    execute_cached(
                        &tx,
                        "UPDATE history SET applied=0 WHERE note_id=?1 AND ordinal=(SELECT MAX(ordinal) FROM history WHERE note_id=?1 AND applied=1)",
                        [&note],
                    )?;
                }
                JournalEvent::Redo => {
                    execute_cached(
                        &tx,
                        "UPDATE history SET applied=1 WHERE note_id=?1 AND ordinal=(SELECT MIN(ordinal) FROM history WHERE note_id=?1 AND applied=0)",
                        [&note],
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn history(&self, note: Id) -> Result<History> {
        self.history_with_document(note, None)
    }
    fn history_with_document(&self, note: Id, document: Option<&Document>) -> Result<History> {
        let mut interner = intern::StrokeInterner::default();
        if let Some(document) = document {
            interner.seed(document);
        }
        let mut undo = vec![];
        let mut redo = vec![];
        let mut query = self
            .connection
            .prepare("SELECT command,applied FROM history WHERE note_id=?1 ORDER BY ordinal")?;
        let mut rows = query.query([note.to_string()])?;
        while let Some(row) = rows.next()? {
            // Decode from SQLite's borrowed slice/text instead of copying a
            // large page/selection snapshot into a temporary String.
            let applied = row.get::<_, bool>(1)?;
            let mut command = binary::decode_command_ref(row.get_ref(0)?)?;
            interner.command(&mut command);
            if applied {
                undo.push(command);
            } else {
                redo.push(command);
            }
        }
        redo.reverse();
        Ok(History::from_commands(undo, redo))
    }
    pub fn draft(&self, note: Id, page: Id, id: Id, value: Option<&Arc<Object>>) -> Result<()> {
        if let Some(value) = value {
            let encoded = binary::encode_object(value)?;
            self.connection.execute(
                "INSERT INTO drafts VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
                params![id.to_string(), note.to_string(), page.to_string(), encoded],
            )?;
        } else {
            self.connection
                .execute("DELETE FROM drafts WHERE id=?1", [id.to_string()])?;
        }
        Ok(())
    }
    pub fn notebooks(&self) -> Result<Vec<Notebook>> {
        let mut q = self
            .connection
            .prepare("SELECT data FROM notebooks ORDER BY id")?;
        let mut out = vec![];
        for row in q.query_map([], |r| r.get::<_, String>(0))? {
            out.push(serde_json::from_str(&row?)?)
        }
        Ok(out)
    }
    pub fn delete_note(&mut self, id: Id) -> Result<()> {
        let note = id.to_string();
        let tx = self.connection.transaction()?;
        tx.execute(
            "DELETE FROM search WHERE rowid IN (SELECT e.id FROM search_entries e JOIN pages p ON p.id=e.page_id WHERE p.note_id=?1)",
            [&note],
        )?;
        tx.execute("DELETE FROM notes WHERE id=?1", [&note])?;
        tx.commit()?;
        Ok(())
    }
    pub fn save_notebook(&self, n: &Notebook) -> Result<()> {
        self.connection.execute(
            "INSERT INTO notebooks VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![n.id.to_string(), serde_json::to_string(n)?],
        )?;
        Ok(())
    }
    pub fn setting_raw(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .query_row("SELECT data FROM settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }
    pub fn setting<T: for<'a> Deserialize<'a>>(&self, key: &str) -> Result<Option<T>> {
        let s = self.setting_raw(key)?;
        Ok(s.map(|s| serde_json::from_str(&s)).transpose()?)
    }
    pub fn save_setting(&self, key: &str, data: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO settings VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET data=excluded.data",
            params![key, data],
        )?;
        Ok(())
    }
    pub fn backup_to(&self, path: &Path) -> Result<()> {
        if path.exists() {
            return Err(Error::Invalid(
                "Backup snapshot destination already exists".into(),
            ));
        }
        let mut target = Connection::open(path)?;
        rusqlite::backup::Backup::new(&self.connection, &mut target)?.run_to_completion(
            256,
            std::time::Duration::from_millis(5),
            None,
        )?;
        Ok(())
    }
    pub fn checkpoint(&self) -> Result<PathBuf> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let backup = self
            .path
            .with_extension(format!("recovery-{}-{seq}.sqlite3", now_ms()));
        self.connection
            .execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()])?;
        self.connection
            .execute_batch("PRAGMA wal_checkpoint(PASSIVE)")?;
        Ok(backup)
    }
    /// Write a gzip-compressed recovery snapshot for background checkpoints,
    /// cutting snapshot disk footprint ~4x-8x while `recovery::recover` reads
    /// both `.sqlite3.gz` and legacy uncompressed `.sqlite3` snapshots.
    pub fn checkpoint_compressed(&self) -> Result<PathBuf> {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let raw = self.checkpoint()?;
        let gz_path = PathBuf::from(format!("{}.gz", raw.display()));
        let tmp_gz = PathBuf::from(format!("{}.gz.part", raw.display()));
        let compress = (|| -> std::io::Result<()> {
            let mut input = std::fs::File::open(&raw)?;
            let output = std::fs::File::create(&tmp_gz)?;
            let mut enc = GzEncoder::new(std::io::BufWriter::new(output), Compression::fast());
            std::io::copy(&mut input, &mut enc)?;
            enc.finish()?.flush()?;
            std::fs::rename(&tmp_gz, &gz_path)?;
            Ok(())
        })();
        if compress.is_ok() {
            let _ = std::fs::remove_file(&raw);
            Ok(gz_path)
        } else {
            let _ = std::fs::remove_file(&tmp_gz);
            Ok(raw)
        }
    }
}
#[derive(Debug)]
pub struct Receipt {
    pub sequence: u64,
    pub result: std::result::Result<(), String>,
}
enum Work {
    Draft {
        note: Id,
        page: Id,
        id: Id,
        value: Option<Arc<Object>>,
    },
    Save(u64, Delta),
    Notebook(Notebook),
    DeleteNotebook(Id),
    DeleteNote(Id),
    Settings(String),
    Checkpoint,
    Flush(mpsc::Sender<std::result::Result<(), String>>),
    Stop,
}
pub type Wakeup = Arc<dyn Fn() + Send + Sync>;

/// Thread-safe signal for waking the UI thread when background work finishes.
#[derive(Clone, Default)]
pub struct WakeupSignal(Arc<std::sync::Mutex<Option<Wakeup>>>);

impl WakeupSignal {
    pub fn set(&self, wakeup: Wakeup) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(wakeup);
        }
    }

    pub fn notify(&self) {
        let wake = self.0.lock().ok().and_then(|guard| guard.clone());
        if let Some(wake) = wake {
            wake();
        }
    }
}

pub struct Persistence {
    sender: mpsc::SyncSender<Work>,
    pub receipts: mpsc::Receiver<Receipt>,
    wakeup: WakeupSignal,
    join: Option<JoinHandle<()>>,
    sequence: u64,
}
impl Persistence {
    pub fn set_wakeup(&self, wakeup: Wakeup) {
        self.wakeup.set(wakeup);
    }
    pub fn new(mut store: Store) -> Self {
        let (sender, receiver) = mpsc::sync_channel(64);
        let (tx, receipts) = mpsc::channel();
        let wakeup = WakeupSignal::default();
        let worker_wakeup = wakeup.clone();
        let join = thread::Builder::new()
            .name("folio-storage".into())
            .spawn(move || {
                let send_receipt = |receipt: Receipt| {
                    if tx.send(receipt).is_ok() {
                        worker_wakeup.notify();
                    }
                };
                let mut error: Option<String> = None;
                let mut failed = std::collections::HashSet::new();
                let mut pending_notebooks = std::collections::HashMap::new();
                let mut pending_deletes = std::collections::HashSet::new();
                let mut pending_note_deletes = std::collections::HashSet::new();
                let mut pending_settings = None;
                let mut last_checkpoint = std::time::Instant::now();
                let mut queued_work: Option<Work> = None;
                loop {
                    let work = match queued_work.take() {
                        Some(work) => work,
                        None => match receiver.recv() {
                            Ok(work) => work,
                            Err(_) => break,
                        },
                    };
                    let mut may_checkpoint = true;
                    match work {
                        Work::Draft {
                            note,
                            page,
                            id,
                            value,
                        } => {
                            if let Err(e) = store.draft(note, page, id, value.as_ref()) {
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            }
                        }
                        Work::Save(sequence, delta) => {
                            let note = delta.metadata.id;
                            pending_note_deletes.remove(&note);
                            let result = if failed.contains(&note) && !delta.authoritative {
                                Err("Earlier save failed; waiting for a complete recovery save"
                                    .to_string())
                            } else {
                                store.save(&delta).map_err(|e| e.to_string())
                            };
                            match &result {
                                Ok(()) => {
                                    failed.remove(&note);
                                    if failed.is_empty()
                                        && pending_notebooks.is_empty()
                                        && pending_deletes.is_empty()
                                        && pending_note_deletes.is_empty()
                                        && pending_settings.is_none()
                                    {
                                        error = None;
                                    }
                                }
                                Err(message) => {
                                    failed.insert(note);
                                    error = Some(message.clone());
                                }
                            }
                            send_receipt(Receipt { sequence, result });
                        }
                        Work::DeleteNotebook(id) => {
                            pending_deletes.insert(id);
                            pending_notebooks.remove(&id);
                            if let Err(e) = store
                                .connection
                                .execute("DELETE FROM notebooks WHERE id=?1", [id.to_string()])
                            {
                                error = Some(e.to_string());
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            } else {
                                pending_deletes.remove(&id);
                            }
                        }
                        Work::DeleteNote(id) => {
                            failed.remove(&id);
                            pending_note_deletes.insert(id);
                            if let Err(e) = store.delete_note(id) {
                                error = Some(e.to_string());
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            } else {
                                pending_note_deletes.remove(&id);
                            }
                        }
                        Work::Notebook(n) => {
                            pending_notebooks.insert(n.id, n.clone());
                            pending_deletes.remove(&n.id);
                            if let Err(e) = store.save_notebook(&n) {
                                error = Some(e.to_string());
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            } else {
                                pending_notebooks.remove(&n.id);
                            }
                        }
                        Work::Settings(data) => {
                            pending_settings = Some(data.clone());
                            if let Err(e) = store.save_setting("preferences", &data) {
                                error = Some(e.to_string());
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            } else {
                                pending_settings = None;
                            }
                        }
                        Work::Checkpoint => match store.checkpoint_compressed() {
                            Ok(path) => {
                                prune_checkpoints(&path);
                                last_checkpoint = std::time::Instant::now();
                            }
                            Err(e) => {
                                send_receipt(Receipt {
                                    sequence: 0,
                                    result: Err(e.to_string()),
                                });
                            }
                        },
                        Work::Flush(reply) => {
                            may_checkpoint = false;
                            pending_notebooks
                                .retain(|_, notebook| store.save_notebook(notebook).is_err());
                            pending_deletes.retain(|id| {
                                store
                                    .connection
                                    .execute("DELETE FROM notebooks WHERE id=?1", [id.to_string()])
                                    .is_err()
                            });
                            pending_note_deletes.retain(|id| store.delete_note(*id).is_err());
                            if pending_settings
                                .as_ref()
                                .is_some_and(|data| store.save_setting("preferences", data).is_ok())
                            {
                                pending_settings = None;
                            }
                            if failed.is_empty()
                                && pending_notebooks.is_empty()
                                && pending_deletes.is_empty()
                                && pending_note_deletes.is_empty()
                                && pending_settings.is_none()
                            {
                                error = None;
                            } else if error.is_none() {
                                error = Some(
                                    "Settings, folders, or deletions are still awaiting a successful save"
                                        .into(),
                                );
                            }

                            let result = if failed.is_empty() {
                                error.clone().map_or(Ok(()), Err)
                            } else {
                                Err(error.clone().unwrap_or_else(|| {
                                    "Some notes still need a successful recovery save".into()
                                }))
                            };
                            if result.is_ok() {
                                let _ = store.connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                            }
                            let _ = reply.send(result);
                        }
                        Work::Stop => break,
                    }
                    if may_checkpoint
                        && last_checkpoint.elapsed().as_secs() > 300
                        && failed.is_empty()
                    {
                        // Do not run VACUUM INTO ahead of already-queued work (such as a shutdown Flush).
                        match receiver.try_recv() {
                            Ok(next) => {
                                queued_work = Some(next);
                            }
                            Err(mpsc::TryRecvError::Empty) => {
                                if let Ok(path) = store.checkpoint_compressed() {
                                    prune_checkpoints(&path);
                                }
                                last_checkpoint = std::time::Instant::now();
                            }
                            Err(mpsc::TryRecvError::Disconnected) => break,
                        }
                    }
                }
                // Truncate WAL and incrementally reclaim freed pages on clean shutdown.
                if failed.is_empty() {
                    let _ = store.connection.execute_batch(
                        "PRAGMA incremental_vacuum(64); PRAGMA wal_checkpoint(TRUNCATE);",
                    );
                }
            })
            .expect("start storage worker");
        Self {
            sender,
            receipts,
            wakeup,
            join: Some(join),
            sequence: 0,
        }
    }
    pub fn save(&mut self, delta: Delta) -> std::result::Result<u64, String> {
        self.sequence += 1;
        self.sender
            .try_send(Work::Save(self.sequence, delta))
            .map_err(|e| match e {
                mpsc::TrySendError::Full(_) => {
                    "Storage queue is full; changes are retained in memory for retry".to_string()
                }
                _ => "Storage worker stopped".to_string(),
            })?;
        Ok(self.sequence)
    }
    pub fn save_blocking(&mut self, delta: Delta) -> std::result::Result<u64, String> {
        self.sequence += 1;
        self.sender
            .send(Work::Save(self.sequence, delta))
            .map_err(|_| "Storage worker stopped".to_string())?;
        Ok(self.sequence)
    }
    pub fn draft(&self, note: Id, page: Id, id: Id, value: Option<Arc<Object>>) {
        let work = Work::Draft {
            note,
            page,
            id,
            value,
        };
        if matches!(work, Work::Draft { value: None, .. }) {
            // Never drop a draft deletion; an orphaned draft would resurrect on reload.
            let _ = self.sender.send(work);
        } else {
            let _ = self.sender.try_send(work);
        }
    }
    pub fn delete_notebook(&self, id: Id) {
        let _ = self.sender.send(Work::DeleteNotebook(id));
    }
    /// Permanently remove a note with its pages, objects, history and
    /// search entries.
    pub fn delete_note(&self, id: Id) {
        let _ = self.sender.send(Work::DeleteNote(id));
    }
    pub fn notebook(&self, n: Notebook) {
        let _ = self.sender.send(Work::Notebook(n));
    }
    pub fn settings(&self, data: String) {
        let _ = self.sender.send(Work::Settings(data));
    }
    pub fn checkpoint(&self) {
        let _ = self.sender.send(Work::Checkpoint);
    }
    pub fn flush(&self) -> std::result::Result<(), String> {
        let (tx, rx) = mpsc::channel();
        self.sender
            .send(Work::Flush(tx))
            .map_err(|_| "Storage worker stopped")?;
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .map_err(|_| "Timed out waiting for storage")?
    }
}
impl Drop for Persistence {
    fn drop(&mut self) {
        let _ = self.sender.send(Work::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}
fn prune_checkpoints(newest: &Path) {
    let Some(parent) = newest.parent() else {
        return;
    };
    let Some(stem) = newest
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.split(".recovery-").next())
    else {
        return;
    };
    if let Ok(entries) = std::fs::read_dir(parent) {
        let mut snapshots: Vec<_> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name().and_then(|s| s.to_str()).is_some_and(|s| {
                    s.starts_with(&format!("{stem}.recovery-"))
                        && (s.ends_with(".sqlite3") || s.ends_with(".sqlite3.gz"))
                })
            })
            .collect();
        snapshots.sort();
        let remove = snapshots.len().saturating_sub(2);
        for p in snapshots.into_iter().take(remove) {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn path() -> PathBuf {
        std::env::temp_dir().join(format!("folio-storage-test-{}.db", Id::new_v4()))
    }
    #[test]
    fn replacement_page_delta_serializes_each_final_object_once() {
        let mut document = Document::new("Replace");
        let object = Arc::new(Object::Text(TextBlock {
            id: Id::new_v4(),
            text: "Final content".into(),
            rect: Rect::new(0., 0., 200., 100.),
            transform: Transform::default(),
            font_family: "sans-serif".into(),
            font_size: 16.,
            color: Color::INK,
            bold: false,
            italic: false,
            underline: false,
            alignment: Alignment::Left,
            list: ListStyle::None,
        }));
        document.pages[0].order.push(object.id());
        document.pages[0]
            .objects
            .insert(object.id(), object.clone());
        let command = Command {
            label: "Replace page".into(),
            changes: vec![Change::Page {
                index: 0,
                before: Some(document.pages[0].clone()),
                after: Some(document.pages[0].clone()),
            }],
        };
        let delta = Delta::command(&document, &command);
        assert_eq!(delta.objects.len(), 1);
        assert!(Arc::ptr_eq(
            delta.objects[0].value.as_ref().unwrap(),
            &object
        ));
        let other = document.pages[0].duplicate();
        let other_object = other.objects[&other.order[0]].clone();
        let other_page = other.id;
        document.pages.extend((0..100).map(|_| Page::new()));
        document.pages.push(other);
        let missing_page = Id::new_v4();
        let command = Command {
            label: "Edit across pages".into(),
            changes: [
                (other_page, other_object.clone()),
                (document.pages[0].id, object.clone()),
                (other_page, other_object.clone()),
                (missing_page, object.clone()),
                (missing_page, object.clone()),
            ]
            .into_iter()
            .map(|(page, object)| Change::Object {
                page,
                id: object.id(),
                before: Some(object.clone()),
                after: Some(object),
                index: 0,
            })
            .collect(),
        };
        let delta = Delta::command(&document, &command);
        assert_eq!(delta.objects.len(), 3);
        assert_eq!(delta.pages.len(), 2);
        assert!(!delta.page_structure_changed);
        assert_eq!(delta.page_ids.len(), 2);
        for (page, expected) in [(other_page, other_object), (document.pages[0].id, object)] {
            let write = delta
                .objects
                .iter()
                .find(|write| write.page == page)
                .unwrap();
            assert!(Arc::ptr_eq(write.value.as_ref().unwrap(), &expected));
        }
        assert!(
            delta
                .objects
                .iter()
                .find(|write| write.page == missing_page)
                .unwrap()
                .value
                .is_none()
        );
        let path = path();
        let mut store = Store::open(&path).unwrap();
        store.save(&Delta::full(&document)).unwrap();
        store.save(&delta).unwrap();
        assert_eq!(store.load(document.metadata.id).unwrap().unwrap(), document);
        // Trashing removes FTS rows and untrash (undo-of-trash) via Change::Metadata re-indexes.
        let mut trashed = document.clone();
        trashed.metadata.trashed = true;
        let trash_cmd = Command {
            label: "Trash".into(),
            changes: vec![Change::Metadata {
                before: document.metadata.clone(),
                after: trashed.metadata.clone(),
            }],
        };
        let indexed_rows = |store: &Store| -> i64 {
            store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM search WHERE note_id=?1",
                    [document.metadata.id.to_string()],
                    |r| r.get(0),
                )
                .unwrap()
        };
        store.save(&Delta::command(&trashed, &trash_cmd)).unwrap();
        assert_eq!(indexed_rows(&store), 0);
        let untrash_cmd = Command {
            label: "Restore".into(),
            changes: vec![Change::Metadata {
                before: trashed.metadata.clone(),
                after: document.metadata.clone(),
            }],
        };
        store.save(&Delta::command(&document, &untrash_cmd)).unwrap();
        assert_eq!(indexed_rows(&store), document.pages.len() as i64);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn legacy_search_rowids_migrate_without_reindexing_and_survive_vacuum() {
        for version in 3..=5 {
            let path = path();
            let mut store = Store::open(&path).unwrap();
            let document = Document::new("Legacy searchable note");
            store.save(&Delta::full(&document)).unwrap();
            store
                .connection
                .execute_batch("DROP TABLE search_entries; UPDATE search SET rowid=1000; VACUUM;")
                .unwrap();
            store
                .connection
                .pragma_update(None, "user_version", version)
                .unwrap();
            assert!(Store::open_reader(&path).is_err());
            drop(store);
            let mut store = Store::open(&path).unwrap();
            let locator: i64 = store
                .connection
                .query_row(
                    "SELECT id FROM search_entries WHERE page_id=?1",
                    [document.pages[0].id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(locator, 1000);
            assert_eq!(store.load(document.metadata.id).unwrap().unwrap(), document);
            store.connection.execute_batch("VACUUM").unwrap();
            store.save(&Delta::full(&document)).unwrap();
            assert_eq!(
                store
                    .connection
                    .query_row("SELECT rowid FROM search", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                locator
            );
            assert_eq!(
                store
                    .connection
                    .query_row(
                        "SELECT count(*) FROM search WHERE search MATCH 'Legacy'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )
                    .unwrap(),
                1
            );
            let reader = Store::open_reader(&path).unwrap();
            assert_eq!(
                reader.load(document.metadata.id).unwrap().unwrap(),
                document
            );
            drop(reader);
            drop(store);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn search_locators_preserve_other_notes_across_rename_trash_restore_and_delete() {
        let path = path();
        let mut store = Store::open(&path).unwrap();
        let mut document = Document::new("First");
        document.pages.push(Page::new());
        let other = Document::new("Unrelated");
        store.save(&Delta::full(&document)).unwrap();
        store.save(&Delta::full(&other)).unwrap();
        let count = |store: &Store, note: Id| {
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM search WHERE note_id=?1",
                    [note.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        let before = document.metadata.clone();
        document.metadata.title = "Renamed".into();
        document.metadata.tags = vec!["tagged".into()];
        let rename = Command {
            label: "Rename".into(),
            changes: vec![Change::Metadata {
                before,
                after: document.metadata.clone(),
            }],
        };
        store.save(&Delta::command(&document, &rename)).unwrap();
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM search WHERE search MATCH 'Renamed AND tagged'",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
        document.metadata.trashed = true;
        store.save(&Delta::full(&document)).unwrap();
        assert_eq!(count(&store, document.metadata.id), 0);
        assert_eq!(count(&store, other.metadata.id), 1);
        let before = document.metadata.clone();
        document.metadata.trashed = false;
        let restore = Command {
            label: "Restore".into(),
            changes: vec![Change::Metadata {
                before,
                after: document.metadata.clone(),
            }],
        };
        store.save(&Delta::command(&document, &restore)).unwrap();
        assert_eq!(count(&store, document.metadata.id), 2);
        let deleted = document.pages.pop().unwrap();
        let delete = Command {
            label: "Delete page".into(),
            changes: vec![Change::Page {
                index: 1,
                before: Some(deleted.clone()),
                after: None,
            }],
        };
        store.save(&Delta::command(&document, &delete)).unwrap();
        assert_eq!(count(&store, document.metadata.id), 1);
        assert_eq!(count(&store, other.metadata.id), 1);
        assert_eq!(
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM search_entries WHERE page_id=?1",
                    [deleted.id.to_string()],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
        let plan: String = store.connection.query_row("EXPLAIN QUERY PLAN DELETE FROM search WHERE rowid=(SELECT id FROM search_entries WHERE page_id=?1)", [document.pages[0].id.to_string()], |row| row.get(3)).unwrap();
        assert!(
            plan.contains('='),
            "FTS rowid lookup must be constrained: {plan}"
        );
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_search_migration_rolls_back_and_annotation_saves_keep_schema_version() {
        let path = path();
        let mut store = Store::open(&path).unwrap();
        let document = Document::new("Original");
        store.save(&Delta::full(&document)).unwrap();
        store.connection.execute_batch("DELETE FROM search_entries; CREATE TRIGGER reject_locator BEFORE INSERT ON search_entries BEGIN SELECT RAISE(ABORT, 'migration fault'); END; PRAGMA user_version=5;").unwrap();
        drop(store);
        assert!(Store::open(&path).is_err());
        let connection = Connection::open(&path).unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                .unwrap(),
            5
        );
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM search", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        connection
            .execute_batch("DROP TRIGGER reject_locator")
            .unwrap();
        drop(connection);
        let mut store = Store::open(&path).unwrap();
        let mut delta = Delta::full(&document);
        delta.journal.push(JournalEvent::Execute(Command {
            label: "Annotation".into(),
            changes: vec![Change::InkText {
                page: document.pages[0].id,
                before: vec![],
                after: vec![],
            }],
        }));
        store.save(&delta).unwrap();
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, u32>(0))
                .unwrap(),
            6
        );
        assert_eq!(store.load(document.metadata.id).unwrap().unwrap(), document);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    /// Run with `cargo test -p folio-storage incremental_save_scaling -- --ignored --nocapture`.
    #[test]
    #[ignore = "manual performance measurement"]
    fn incremental_save_scaling() {
        for unrelated in [0, 10_000] {
            let path = path();
            let mut store = Store::open(&path).unwrap();
            let document = Document::new("Active note");
            let delta = Delta::full(&document);
            store.save(&delta).unwrap();
            let tx = store.connection.transaction().unwrap();
            for _ in 0..unrelated {
                let note = Document::new("Unrelated note");
                let header = &Delta::full(&note).pages[0];
                tx.execute(
                    "INSERT INTO notes VALUES(?1,?2)",
                    params![
                        note.metadata.id.to_string(),
                        serde_json::to_string(&note.metadata).unwrap()
                    ],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO pages VALUES(?1,?2,0,?3)",
                    params![
                        header.id.to_string(),
                        note.metadata.id.to_string(),
                        serde_json::to_string(header).unwrap()
                    ],
                )
                .unwrap();
                tx.execute("INSERT INTO search(note_id,page_id,title,tags,body) VALUES(?1,?2,'Unrelated note','','background text')", params![note.metadata.id.to_string(), header.id.to_string()]).unwrap();
            }
            tx.commit().unwrap();
            // Populate the derived locator table when running the optimized schema.
            if store
                .connection
                .prepare("SELECT 1 FROM search_entries")
                .is_ok()
            {
                store.connection.execute("INSERT OR IGNORE INTO search_entries(id,page_id) SELECT rowid,page_id FROM search", []).unwrap();
            }
            for _ in 0..5 {
                store.save(&delta).unwrap();
            }
            let started = std::time::Instant::now();
            for _ in 0..100 {
                store.save(&delta).unwrap();
            }
            eprintln!(
                "unrelated_pages={unrelated}, mean_save_us={:.1}",
                started.elapsed().as_secs_f64() * 10_000.
            );
            drop(store);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn reader_works_during_a_write_and_never_creates_or_modifies_a_database() {
        let path = path();
        assert!(Store::open_reader(&path).is_err());
        assert!(!path.exists());
        let mut writer = Store::open(&path).unwrap();
        let document = Document::new("Before commit");
        writer.save(&Delta::full(&document)).unwrap();
        let transaction = writer.connection.unchecked_transaction().unwrap();
        transaction
            .execute("UPDATE notes SET metadata='not committed'", [])
            .unwrap();
        let reader = Store::open_reader(&path).unwrap();
        assert_eq!(
            reader.load(document.metadata.id).unwrap().unwrap(),
            document
        );
        assert!(reader.connection.execute("DELETE FROM notes", []).is_err());
        transaction.rollback().unwrap();
        drop(reader);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn read_transaction_keeps_document_and_history_on_one_snapshot() {
        let path = path();
        let mut writer = Store::open(&path).unwrap();
        let mut document = Document::new("Before");
        writer.save(&Delta::full(&document)).unwrap();
        let reader = Store::open_reader(&path).unwrap();
        // A concurrent commit between the first document query and history
        // query must remain invisible until the reader ends its transaction.
        let transaction = reader.connection.unchecked_transaction().unwrap();
        assert_eq!(
            reader.load_snapshot(document.metadata.id).unwrap().unwrap(),
            document
        );
        let before = document.metadata.clone();
        let mut after = before.clone();
        after.title = "After".into();
        let command = Command {
            label: "Rename".into(),
            changes: vec![Change::Metadata { before, after }],
        };
        let mut history = History::default();
        history.execute(command.clone(), &mut document);
        let mut delta = Delta::command(&document, &command);
        delta.journal.push(JournalEvent::Execute(command));
        writer.save(&delta).unwrap();
        assert!(!reader.history(document.metadata.id).unwrap().can_undo());
        transaction.commit().unwrap();
        let (loaded, history) = reader
            .load_with_history(document.metadata.id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded, document);
        assert!(history.can_undo());
        assert!(reader.load_with_history(Id::new_v4()).unwrap().is_none());
        drop(reader);
        drop(writer);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn version_two_search_migration_preserves_documents_and_undo() {
        let path = path();
        let mut store = Store::open(&path).unwrap();
        let mut document = Document::new("Old notebook");
        document.metadata.tags = vec!["work".into()];
        let text = Object::Text(TextBlock {
            id: Id::new_v4(),
            text: "Typed content".into(),
            rect: Rect::new(20., 20., 200., 80.),
            transform: Transform::default(),
            font_family: "sans-serif".into(),
            font_size: 20.,
            color: Color::INK,
            bold: false,
            italic: false,
            underline: false,
            alignment: Alignment::Left,
            list: ListStyle::None,
        });
        let group = InkGroup {
            id: Id::new_v4(),
            stroke_ids: vec![],
            bounding_box: Rect::new(20., 20., 50., 30.),
            level: GroupLevel::Line,
            recognized_text: Some("obsoleteocr".into()),
            alternatives: vec![],
            confidence: None,
            language: "eng".into(),
            engine: Some("trocr".into()),
            revision: 0,
        };
        let page = &mut document.pages[0];
        page.groups.push(group.clone());
        page.order.push(text.id());
        page.objects.insert(text.id(), Arc::new(text));
        let mut history = History::default();
        history.execute(
            Command {
                label: "Legacy recognition metadata".into(),
                changes: vec![Change::Groups {
                    page: document.pages[0].id,
                    before: vec![],
                    after: vec![group.clone()],
                }],
            },
            &mut document,
        );
        let mut delta = Delta::full(&document);
        delta.journal = vec![JournalEvent::Replace(history.clone())];
        store.save(&delta).unwrap();
        store
            .connection
            .execute("UPDATE search SET body='obsoleteocr Typed content'", [])
            .unwrap();
        store
            .connection
            .pragma_update(None, "user_version", 2)
            .unwrap();
        drop(store);

        let store = Store::open(path).unwrap();
        let loaded = store.load(document.metadata.id).unwrap().unwrap();
        assert_eq!(loaded, document);
        assert_eq!(
            serde_json::to_value(store.history(document.metadata.id).unwrap()).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
        assert!(store.history(document.metadata.id).unwrap().can_undo());
        assert_eq!(loaded.pages[0].groups, vec![group]);
        assert_eq!(loaded.pages[0].text(), "Typed content");
        let count = |word: &str| {
            store
                .connection
                .query_row(
                    "SELECT count(*) FROM search WHERE search MATCH ?1",
                    [word],
                    |r| r.get::<_, u32>(0),
                )
                .unwrap()
        };
        assert_eq!(count("obsoleteocr"), 0);
        assert_eq!(count("Typed"), 1);
        assert_eq!(count("notebook"), 1);
        assert_eq!(count("work"), 1);
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            6
        );
    }
    #[test]
    fn math_links_roundtrip_and_keep_current_schema() {
        let path = path();
        let mut store = Store::open(&path).unwrap();
        let mut document = Document::new("Live calculation");
        store.save(&Delta::full(&document)).unwrap();
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            6
        );
        let id = Id::new_v4();
        let source = Id::new_v4();
        let link = MathLink {
            expression: "a*2=".into(),
            operation: "auto".into(),
            variable: "x".into(),
            domain: "real".into(),
            angle: "radians".into(),
            method: String::new(),
            x_min: -10.,
            x_max: 10.,
            live: true,
            sources: vec![source],
            ink_region: Some(Rect::new(20., 20., 360., 64.)),
            last_error: Some("The source expression no longer parses".into()),
        };
        let equation = Object::Equation(Equation {
            id,
            latex: "10".into(),
            rendered_svg: None,
            rect: Rect::new(20., 100., 180., 64.),
            source_strokes: vec![],
            transform: Transform::default(),
            math_link: Some(Box::new(link)),
        });
        document.pages[0].order.push(id);
        document.pages[0].objects.insert(id, Arc::new(equation));
        store.save(&Delta::full(&document)).unwrap();
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            6
        );
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.load(document.metadata.id).unwrap().unwrap(), document);
        document.pages[0].order.clear();
        document.pages[0].objects.clear();
        store.save(&Delta::full(&document)).unwrap();
        assert_eq!(
            store
                .connection
                .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                .unwrap(),
            6
        );
        drop(store);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn durable_roundtrip_and_incremental_delete() {
        let p = path();
        let mut s = Store::open(&p).unwrap();
        let mut d = Document::new("研究 notes");
        s.save(&Delta::full(&d)).unwrap();
        assert_eq!(s.load(d.metadata.id).unwrap().unwrap(), d);
        let page = d.pages[0].id;
        let t = Object::Text(TextBlock {
            id: Id::new_v4(),
            text: "search me".into(),
            rect: Rect::new(1., 2., 100., 20.),
            transform: Transform::default(),
            font_family: "sans-serif".into(),
            font_size: 16.,
            color: Color::INK,
            bold: false,
            italic: false,
            underline: false,
            alignment: Alignment::Left,
            list: ListStyle::None,
        });
        let id = t.id();
        let cmd = Command {
            label: "text".into(),
            changes: vec![Change::Object {
                page,
                id,
                before: None,
                after: Some(Arc::new(t)),
                index: 0,
            }],
        };
        cmd.apply(&mut d, true);
        s.save(&Delta::command(&d, &cmd)).unwrap();
        drop(s);
        let mut s = Store::open(&p).unwrap();
        let loaded = s.load(d.metadata.id).unwrap().unwrap();
        assert_eq!(loaded, d);
        loaded.validate().unwrap();
        cmd.apply(&mut d, false);
        s.save(&Delta::command(&d, &cmd)).unwrap();
        assert!(
            s.load(d.metadata.id).unwrap().unwrap().pages[0]
                .objects
                .is_empty()
        );
        // Strokes persist as compact FLS1 binary blobs while legacy JSON rows stay readable.
        let stroke = Object::Stroke(InkStroke {
            id: Id::new_v4(),
            raw: Arc::new(
                vec![
                    StrokePoint {
                        timestamp: 100,
                        x: -0.0,
                        y: 12.5,
                        pressure: 0.75,
                        tilt_x: -0.0,
                        tilt_y: 4.5,
                        buttons: 2,
                    },
                    StrokePoint::new(Point::new(10., 20.), 0.5, 108),
                ]
                .into(),
            ),
            path: Arc::new(
                vec![
                    PathPoint {
                        position: Point::new(0., 12.5),
                        radius: 2.0,
                    },
                    PathPoint {
                        position: Point::new(10., 20.),
                        radius: 1.5,
                    },
                ]
                .into(),
            ),
            style: PenStyle::default(),
            transform: Transform::translate(5., -3.),
            created_at: 42,
            fragment_path: Some(vec![PathPoint {
                position: Point::new(1., 13.),
                radius: 2.0,
            }]),
            refined_path: Some(vec![PathPoint {
                position: Point::new(2., 14.),
                radius: 1.8,
            }]),
            refinement_enabled: true,
        });
        let stroke_id = stroke.id();
        let add_stroke = Command {
            label: "stroke".into(),
            changes: vec![Change::Object {
                page,
                id: stroke_id,
                before: None,
                after: Some(Arc::new(stroke.clone())),
                index: 0,
            }],
        };
        add_stroke.apply(&mut d, true);
        s.save(&Delta::command(&d, &add_stroke)).unwrap();
        let stored_blob: Vec<u8> = s
            .connection
            .query_row(
                "SELECT data FROM objects WHERE id=?1",
                [stroke_id.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(stored_blob.starts_with(b"FLS2"));
        assert!(
            binary::decode_object_value(rusqlite::types::Value::Blob(
                stored_blob[..stored_blob.len() - 1].to_vec()
            ))
            .is_err()
        );
        let reloaded = s.load(d.metadata.id).unwrap().unwrap();
        assert_eq!(reloaded, d);
        if let Object::Stroke(loaded_stroke) = reloaded.pages[0].objects[&stroke_id].as_ref() {
            assert_eq!(
                loaded_stroke.raw.first().unwrap().x.to_bits(),
                (-0.0_f32).to_bits()
            );
            assert_eq!(
                loaded_stroke.raw.first().unwrap().tilt_x.to_bits(),
                (-0.0_f32).to_bits()
            );
        } else {
            panic!("expected stroke");
        }
        // Overwrite with legacy JSON text and confirm seamless read fallback.
        s.connection
            .execute(
                "UPDATE objects SET data=?2 WHERE id=?1",
                params![stroke_id.to_string(), serde_json::to_string(&stroke).unwrap()],
            )
            .unwrap();
        assert_eq!(s.load(d.metadata.id).unwrap().unwrap(), d);
    }
    #[test]
    fn recovery_is_a_valid_database() {
        let p = path();
        let mut s = Store::open(&p).unwrap();
        let d = Document::new("snapshot");
        s.save(&Delta::full(&d)).unwrap();
        let snapshot = s.checkpoint().unwrap();
        let restored = Store::open(snapshot).unwrap();
        assert_eq!(restored.load(d.metadata.id).unwrap().unwrap(), d);
    }
    #[test]
    fn worker_flush_and_reload() {
        let p = path();
        let store = Store::open(&p).unwrap();
        store.connection.execute_batch("CREATE TABLE writes(kind TEXT);
            CREATE TRIGGER notebook_insert AFTER INSERT ON notebooks BEGIN INSERT INTO writes VALUES('notebook'); END;
            CREATE TRIGGER notebook_update AFTER UPDATE ON notebooks BEGIN INSERT INTO writes VALUES('notebook'); END;
            CREATE TRIGGER notebook_delete AFTER DELETE ON notebooks BEGIN INSERT INTO writes VALUES('delete'); END;
            CREATE TRIGGER settings_insert AFTER INSERT ON settings BEGIN INSERT INTO writes VALUES('settings'); END;
            CREATE TRIGGER settings_update AFTER UPDATE ON settings BEGIN INSERT INTO writes VALUES('settings'); END;").unwrap();
        let mut worker = Persistence::new(store);
        let d = Document::new("worker");
        let folder = Notebook {
            id: Id::new_v4(),
            name: "folder".into(),
            parent: None,
        };
        worker.notebook(folder.clone());
        worker.settings("{}".into());
        worker.delete_notebook(folder.id);
        worker.save(Delta::full(&d)).unwrap();
        worker.flush().unwrap();
        let reader = Connection::open(&p).unwrap();
        let writes = || {
            reader
                .query_row("SELECT COUNT(*) FROM writes", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(writes(), 3, "Flush must not repeat successful writes");
        worker.flush().unwrap();
        assert_eq!(writes(), 3);
        reader.execute_batch("CREATE TRIGGER fail_settings BEFORE UPDATE ON settings BEGIN SELECT RAISE(FAIL,'disk unavailable'); END;").unwrap();
        worker.settings("{\"retry\":true}".into());
        assert!(worker.flush().is_err());
        reader.execute_batch("DROP TRIGGER fail_settings").unwrap();
        worker.flush().unwrap();
        assert_eq!(writes(), 4);
        worker.flush().unwrap();
        assert_eq!(writes(), 4);
        assert_eq!(
            reader
                .query_row(
                    "SELECT data FROM settings WHERE key='preferences'",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "{\"retry\":true}"
        );
        drop(worker);
        assert_eq!(
            Store::open(p)
                .unwrap()
                .load(d.metadata.id)
                .unwrap()
                .unwrap(),
            d
        );
    }
}
#[cfg(test)]
mod resilience_tests {
    use super::*;
    #[test]
    fn recovery_preserves_corrupt_original_and_uses_a_valid_snapshot() {
        let root = std::env::temp_dir().join(format!("folio-recovery-{}", Id::new_v4()));
        std::fs::create_dir_all(root.join("assets")).unwrap();
        let database = root.join("notes.sqlite3");
        let mut store = Store::open(&database).unwrap();
        let document = Document::new("Recovered journal");
        store.save(&Delta::full(&document)).unwrap();
        // Exercise startup read-ahead on a database larger than its threshold,
        // with a newer committed WAL value that must win over the main file.
        let padding = "x".repeat(5 * 1024 * 1024);
        store
            .save_setting("large-setting", &serde_json::to_string(&padding).unwrap())
            .unwrap();
        store.checkpoint().unwrap();
        store.save_setting("large-setting", "\"from WAL\"").unwrap();
        let reader = Store::open(&database).unwrap();
        assert_eq!(
            reader
                .setting::<String>("large-setting")
                .unwrap()
                .as_deref(),
            Some("from WAL")
        );
        assert_eq!(
            reader.load(document.metadata.id).unwrap().unwrap(),
            document
        );
        drop(reader);
        drop(store);
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&database)
                .unwrap();
            file.write_all(b"broken database").unwrap();
        }
        let before = std::fs::read(&database).unwrap();
        assert!(Store::open(&database).is_err());
        let report = recovery::recover(&root).unwrap();
        assert!(report.snapshot.is_some());
        assert_eq!(report.recovered_notes, 1);
        assert_eq!(std::fs::read(&database).unwrap(), before);
        let recovered = Store::open(report.destination.join("notes.sqlite3")).unwrap();
        assert_eq!(
            recovered.load(document.metadata.id).unwrap().unwrap(),
            document
        );
        assert_eq!(
            recovered.setting::<String>("large-setting").unwrap(),
            Some(padding)
        );
    }
    #[test]
    fn disk_full_rolls_back_an_entire_command() {
        let root = std::env::temp_dir().join(format!("folio-full-{}.db", Id::new_v4()));
        let mut store = Store::open(&root).unwrap();
        let document = Document::new("Keep me");
        store.save(&Delta::full(&document)).unwrap();
        let count: i64 = store
            .connection
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        store
            .connection
            .execute_batch(&format!("PRAGMA max_page_count={count}"))
            .unwrap();
        let mut oversized = document.clone();
        oversized.metadata.title = "large".repeat(40000);
        assert!(store.save(&Delta::full(&oversized)).is_err());
        assert_eq!(store.load(document.metadata.id).unwrap().unwrap(), document);
    }
    #[test]
    fn garbage_collection_keeps_assets_referenced_by_undo() {
        let root = std::env::temp_dir().join(format!("folio-gc-{}", Id::new_v4()));
        std::fs::create_dir_all(root.join("assets")).unwrap();
        let mut store = Store::open(root.join("notes.sqlite3")).unwrap();
        let mut document = Document::new("undo");
        let page = document.pages[0].id;
        let object = Arc::new(Object::Image(ImageObject {
            id: Id::new_v4(),
            asset: "needed.png".into(),
            rect: Rect::new(0., 0., 20., 20.),
            transform: Transform::default(),
            crop: None,
        }));
        document.pages[0].order.push(object.id());
        document.pages[0]
            .objects
            .insert(object.id(), object.clone());
        store.save(&Delta::full(&document)).unwrap();
        let command = Command {
            label: "Delete".into(),
            changes: vec![Change::Object {
                page,
                id: object.id(),
                before: Some(object),
                after: None,
                index: 0,
            }],
        };
        command.apply(&mut document, true);
        let mut delta = Delta::command(&document, &command);
        delta.journal.push(JournalEvent::Execute(command));
        store.save(&delta).unwrap();
        for name in ["needed.png", "orphan.png"] {
            std::fs::write(root.join("assets").join(name), b"test").unwrap();
        }
        drop(store);
        assert_eq!(recovery::quarantine_orphans(&root).unwrap(), 1);
        assert!(root.join("assets/needed.png").is_file());
        assert!(!root.join("assets/orphan.png").exists());

        // Same-ID Change::Page replacement removing an object must delete the removed
        // object row so Delta::command + Store::load remains valid.
        let mut store = Store::open(root.join("notes.sqlite3")).unwrap();
        let mut page_doc = Document::new("Same-ID replace");
        let extra = Arc::new(Object::Text(TextBlock {
            id: Id::new_v4(),
            text: "to remove".into(),
            rect: Rect::new(0., 0., 50., 20.),
            transform: Transform::default(),
            font_family: "sans-serif".into(),
            font_size: 14.,
            color: Color::INK,
            bold: false,
            italic: false,
            underline: false,
            alignment: Alignment::Left,
            list: ListStyle::None,
        }));
        page_doc.pages[0].order.push(extra.id());
        page_doc.pages[0].objects.insert(extra.id(), extra);
        store.save(&Delta::full(&page_doc)).unwrap();
        let before_page = page_doc.pages[0].clone();
        let mut after_page = before_page.clone();
        after_page.order.clear();
        after_page.objects.clear();
        let cmd = Command {
            label: "Replace page".into(),
            changes: vec![Change::Page {
                index: 0,
                before: Some(before_page),
                after: Some(after_page),
            }],
        };
        cmd.apply(&mut page_doc, true);
        store.save(&Delta::command(&page_doc, &cmd)).unwrap();
        let loaded = store.load(page_doc.metadata.id).unwrap().unwrap();
        assert!(loaded.pages[0].objects.is_empty());
        assert!(loaded.pages[0].order.is_empty());
    }
}
